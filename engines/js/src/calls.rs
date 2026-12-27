//! Callers and callees of what TypeScript has none for: constants and properties that hold a
//! function made by another, such as `const Card = memo((props) => ..)`, and unwritten methods.

use crate::commonjs::is_js;
use crate::outline::kinds;
use crate::refactor::{File, node_at, walk, with_file};
use crate::{Answer, Engine, text};
use serde_json::{Value, json};
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

const MODULE: u32 = 2;
const CLASS: u32 = 5;
const METHOD: u32 = 6;
const PROPERTY: u32 = 7;
const CONSTRUCTOR: u32 = 9;
const FUNCTION: u32 = 12;
const VARIABLE: u32 = 13;

pub fn prepare(e: &Engine, p: &Value) -> Answer {
    let left = crate::untyped::canonical(e, p);
    let p = left.as_ref().unwrap_or(p);
    // tsrs knows `exports.a = function () {}`, but none of its callers.
    if p["textDocument"]["uri"].as_str().is_some_and(is_js) {
        let mut found = definitions(e, p)?;
        if found.is_empty() {
            found = crate::untyped::declarations(e, p)?;
        }
        let assigned: Vec<Value> = found.iter().filter_map(|l| declared(e, l)).filter(|i| i["data"] == "value" && i["assigned"] == true).collect();
        if !assigned.is_empty() {
            return Ok(json!(assigned));
        }
    }
    let found = e.ask("textDocument/prepareCallHierarchy", p.clone())?;
    if found.as_array().is_some_and(|a| !a.is_empty()) {
        return Ok(found);
    }
    let items: Vec<Value> = definitions(e, p)?.iter().filter_map(|l| declared(e, l)).collect();
    Ok(if items.is_empty() { Value::Null } else { json!(items) })
}

/// Whether `prepare` made this item, so that tsrs knows nothing about it.
pub fn is_ours(item: &Value) -> bool {
    item["data"] == "value"
}

fn definitions(e: &Engine, p: &Value) -> Result<Vec<Value>, Value> {
    Ok(match e.ask("textDocument/definition", json!({"textDocument": p["textDocument"], "position": p["position"]}))? {
        Value::Array(a) => a,
        Value::Null => Vec::new(),
        one => vec![one],
    })
}

fn item(f: &File, uri: &str, name: P<Node>, whole: P<Node>, kind: u32) -> Value {
    json!({
        "name": f.text[f.start(name)..f.end(name)], "kind": kind, "uri": uri,
        "range": text::range(f.text, f.start(whole), f.end(whole)),
        "selectionRange": text::range(f.text, f.start(name), f.end(name)),
    })
}

/// The variable, property or method whose name is at a location.
fn declared(e: &Engine, location: &Value) -> Option<Value> {
    let uri = location["uri"].as_str()?;
    let found = with_file(e, uri, |f| {
        let at = text::offset(f.text, &location["range"]["start"]);
        let name = node_at(f, &(at..at))?;
        if let Some((whole, value)) = assignment(name) {
            let mut item = item(f, uri, name, whole, if ast::is_function_like(value) { FUNCTION } else { PROPERTY });
            item["data"] = json!("value");
            item["assigned"] = json!(true);
            return Some(item);
        }
        let whole = name.parent().filter(|p| p.name() == Some(name))?;
        let kind = match whole.kind() {
            Kind::VariableDeclaration => kinds(f).get(&f.start(name)).copied().unwrap_or(VARIABLE),
            Kind::BindingElement | Kind::Parameter => VARIABLE,
            Kind::PropertyDeclaration | Kind::PropertySignature | Kind::PropertyAssignment => PROPERTY,
            Kind::MethodSignature | Kind::MethodDeclaration => METHOD,
            Kind::FunctionDeclaration => FUNCTION,
            Kind::ClassDeclaration => CLASS,
            _ => return None,
        };
        let mut item = item(f, uri, name, whole, kind);
        item["data"] = json!("value");
        Some(item)
    });
    found.ok()?
}

/// For the `b` of `a.b = c`, all of it and `c`.
fn assignment(name: P<Node>) -> Option<(P<Node>, P<Node>)> {
    let member = name.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() == Some(name))?;
    let whole = member.parent().filter(|p| p.kind() == Kind::BinaryExpression && ast::is_assignment_expression(*p, true))?;
    let whole_as = whole.as_binary_expression();
    (whole_as.left == member).then(|| (whole, whole_as.right.get()))
}

/// The call, `new`, tag or template whose callee is the name `n`.
fn call_of(n: P<Node>) -> Option<P<Node>> {
    let parent = n.parent()?;
    let callee = if parent.kind() == Kind::PropertyAccessExpression && parent.name() == Some(n) { parent } else { n };
    let call = callee.parent()?;
    let called = match call.kind() {
        Kind::CallExpression | Kind::NewExpression => call.expression() == Some(callee),
        Kind::JsxOpeningElement | Kind::JsxSelfClosingElement => call.tag_name() == callee,
        Kind::TaggedTemplateExpression => call.as_tagged_template_expression().tag == callee,
        _ => false,
    };
    called.then_some(call)
}

/// The function a call is in: its name, or that of what it is assigned to.
fn around(f: &File, uri: &str, call: P<Node>) -> Value {
    let mut inside = false;
    let mut n = call;
    while let Some(p) = n.parent() {
        let named = p.name().filter(|name| name.kind() != Kind::ObjectBindingPattern && name.kind() != Kind::ArrayBindingPattern);
        let found = match p.kind() {
            Kind::FunctionDeclaration => named.map(|n| (n, FUNCTION)),
            Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor => named.map(|n| (n, METHOD)),
            Kind::VariableDeclaration if inside => named.map(|n| (n, FUNCTION)),
            Kind::PropertyDeclaration => named.map(|n| (n, PROPERTY)),
            Kind::BinaryExpression if inside && ast::is_assignment_expression(p, true) => {
                let left = p.as_binary_expression().left;
                left.name().filter(|_| left.kind() == Kind::PropertyAccessExpression).map(|n| (n, FUNCTION))
            }
            _ => None,
        };
        if let Some((name, kind)) = found {
            return item(f, uri, name, p, kind);
        }
        if p.kind() == Kind::Constructor {
            let start = f.start(p);
            let word = text::range(f.text, start, start + f.text[start..].find('(').unwrap_or(0));
            let class = p.parent().and_then(|c| c.name()).map_or("", |n| n.text());
            return json!({"name": "constructor", "detail": class, "kind": CONSTRUCTOR, "uri": uri, "range": text::range(f.text, start, f.end(p)), "selectionRange": word});
        }
        inside |= ast::is_function_like(p);
        n = p;
    }
    let file = uri.rsplit('/').next().unwrap_or(uri);
    let start = json!({"line": 0, "character": 0});
    json!({"name": file, "kind": MODULE, "uri": uri, "range": text::range(f.text, 0, f.text.len()), "selectionRange": {"start": start, "end": start}})
}

/// Adds a call from or to `item`, which other calls may have named before.
fn add(out: &mut Vec<Value>, side: &str, item: Value, range: Value) {
    let same = |c: &&mut Value| c[side]["uri"] == item["uri"] && c[side]["selectionRange"] == item["selectionRange"];
    match out.iter_mut().find(same).and_then(|c| c["fromRanges"].as_array_mut()) {
        Some(ranges) => ranges.push(range),
        None => out.push(json!({side: item, "fromRanges": [range]})),
    }
}

/// Where the constructor of an item starts, if that is a class or a constructor.
pub fn constructor(e: &Engine, item: &Value) -> Option<Value> {
    let uri = item["uri"].as_str()?;
    with_file(e, uri, |f| {
        let at = text::offset(f.text, &item["selectionRange"]["start"]);
        let class = ast::find_ancestor(node_at(f, &(at..at))?, |n| n.kind() == Kind::Constructor || ast::is_class_like(n) || ast::is_function_like(n))?;
        let of = match class.kind() {
            Kind::Constructor => class,
            _ if ast::is_class_like(class) => class.members().iter().copied().find(|m| m.kind() == Kind::Constructor && m.body().is_some())?,
            _ => return None,
        };
        let start = f.start(of);
        Some(text::position(f.text, start + f.text[start..f.end(of)].find("constructor")?))
    })
    .ok()?
}

/// Adds callers to those that are known.
pub fn merge(known: &mut Value, more: Value) {
    let Value::Array(more) = more else { return };
    if !known.is_array() {
        *known = json!([]);
    }
    let known = known.as_array_mut().expect("just made");
    for c in more {
        for r in c["fromRanges"].as_array().into_iter().flatten() {
            add(known, "from", c["from"].clone(), r.clone());
        }
    }
}

/// `usages` are the references to the item.
pub fn callers(e: &Engine, usages: &[Value]) -> Value {
    let mut files: Vec<&str> = usages.iter().filter_map(|l| l["uri"].as_str()).collect();
    files.sort_unstable();
    files.dedup();
    let mut out = Vec::new();
    for uri in files {
        let _ = with_file(e, uri, |f| {
            for l in usages.iter().filter(|l| l["uri"] == uri) {
                let at = text::offset(f.text, &l["range"]["start"])..text::offset(f.text, &l["range"]["end"]);
                if let Some(call) = node_at(f, &at).and_then(call_of) {
                    add(&mut out, "from", around(f, uri, call), l["range"].clone());
                }
            }
        });
    }
    json!(out)
}

/// The ranges of the names that are called in an item.
fn called(e: &Engine, from: &Value) -> Result<Vec<Value>, Value> {
    let uri = from["uri"].as_str().unwrap_or("");
    with_file(e, uri, |f| {
        let whole = text::offset(f.text, &from["range"]["start"])..text::offset(f.text, &from["range"]["end"]);
        let mut names = Vec::new();
        walk(f.file.as_node(), &mut |n| {
            // `<div>` calls nothing.
            let plain = |call: P<Node>| {
                matches!(call.kind(), Kind::JsxOpeningElement | Kind::JsxSelfClosingElement) && call.tag_name() == n && f.text[f.start(n)..].starts_with(|c: char| c.is_ascii_lowercase())
            };
            if n.kind() == Kind::Identifier && whole.contains(&f.start(n)) && call_of(n).is_some_and(|c| !plain(c)) {
                names.push(text::range(f.text, f.start(n), f.end(n)));
            }
            true
        });
        names
    })
}

/// What tsrs knows to be called, with overloads as one, and methods that go by name.
pub fn known_callees(e: &Engine, p: &Value) -> Answer {
    let mut found: Vec<Value> = match e.ask("callHierarchy/outgoingCalls", p.clone())? {
        Value::Array(a) => a,
        _ => Vec::new(),
    };
    // The same calls lead to each declaration of a function that has several.
    let mut seen: Vec<(Value, Value)> = Vec::new();
    found.retain(|c| {
        let key = (c["to"]["name"].clone(), c["fromRanges"].clone());
        let new = !seen.contains(&key);
        if new {
            seen.push(key);
        }
        new
    });
    let from = &p["item"];
    let uri = from["uri"].as_str().unwrap_or("");
    {
        let known = |r: &Value, all: &[Value]| all.iter().any(|c| c["fromRanges"].as_array().is_some_and(|a| a.iter().any(|k| k["start"] == r["start"] || k["end"] == r["end"])));
        let mut by_name = false;
        for range in called(e, from)? {
            if known(&range, &found) {
                continue;
            }
            let place = json!({"textDocument": {"uri": uri}, "position": range["start"]});
            let at = definitions(e, &place)?;
            if !at.is_empty() {
                // `const { load } = await import("./load")`, `let load = () => ..`
                let is_known = |to: &Value| to.as_array().is_some_and(|a| a.iter().any(|t| t["kind"] != VARIABLE));
                let mut to = prepare(e, &place)?;
                if !is_known(&to) && let [one] = at.as_slice() {
                    let there = json!({"textDocument": {"uri": one["uri"]}, "position": one["range"]["start"]});
                    let next = definitions(e, &there)?;
                    if let Some(d) = next.first().filter(|d| !crate::commonjs::same(d, one)) {
                        to = prepare(e, &json!({"textDocument": {"uri": d["uri"]}, "position": d["range"]["start"]}))?;
                    }
                }
                for to in to.as_array().into_iter().flatten().filter(|t| t["kind"] != VARIABLE) {
                    add(&mut found, "to", to.clone(), range.clone());
                }
                continue;
            }
            if !is_js(uri) {
                continue;
            }
            for to in crate::untyped::declarations(e, &place)?.iter().filter_map(|l| declared(e, l)) {
                by_name = true;
                add(&mut found, "to", to, range.clone());
            }
        }
        if by_name {
            e.note("some are matched by name, since the types of these values are not known");
        }
    }
    Ok(json!(found))
}

pub fn callees(e: &Engine, from: &Value) -> Answer {
    let uri = from["uri"].as_str().unwrap_or("");
    let mut out = Vec::new();
    for range in called(e, from)? {
        let place = json!({"textDocument": {"uri": uri}, "position": range["start"]});
        // tsrs knows functions better; it has nothing for the kind that brought us here.
        for to in prepare(e, &place)?.as_array().into_iter().flatten() {
            add(&mut out, "to", to.clone(), range.clone());
        }
    }
    Ok(json!(out))
}
