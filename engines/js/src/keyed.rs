//! Usages of a property in strings that name it: `Pick<T, "name">`, `const k: keyof T = "name"`,
//! `get(t, "name")` with `K extends keyof T`. TypeScript finds only `t["name"]` and `T["name"]`.

use crate::refactor::{File, node_at, with_file};
use crate::through::{Key, keys};
use crate::{Engine, text};
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use tsrs_ast::{self as ast, Kind, Node, Symbol, SymbolFlags};
use tsrs_checker::{ContextFlags, Type, TypeFlags};
use tsrs_core::P;

/// The property that a place names, and where it is declared.
pub fn property_at(f: &mut File, at: usize) -> Option<(String, Vec<Key>)> {
    let n = node_at(f, &(at..at)).filter(|n| matches!(n.kind(), Kind::Identifier | Kind::StringLiteral))?;
    let symbol = f.checker.get_symbol_at_location_exported(n)?;
    let kinds = SymbolFlags::Property | SymbolFlags::Method | SymbolFlags::Accessor;
    (symbol.flags().intersects(kinds) && n.text() == symbol.name()).then(|| (symbol.name().to_owned(), keys(symbol)))
}

/// Strings that name the property at a position and are not `known`.
pub fn missing(e: &Engine, p: &Value, known: &[Value]) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let asked = with_file(e, uri, |f| property_at(f, text::offset(f.text, &p["position"])))?;
    let Some((word, declared)) = asked.filter(|(w, _)| !w.is_empty()) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for file in e.files_mentioning(&word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri) else { continue };
        let quoted = |at: usize| {
            let before = source[..at].chars().next_back();
            before.is_some_and(|c| matches!(c, '"' | '\'' | '`')) && source[at + word.len()..].chars().next() == before
        };
        let places = text::mentions(&source, &word).filter(|at| quoted(*at));
        let places: Vec<(usize, Value)> =
            places.map(|at| (at, json!({"uri": uri, "range": text::range(&source, at, at + word.len())}))).filter(|(_, l)| !known.iter().any(|k| crate::commonjs::same(k, l))).collect();
        if places.is_empty() {
            continue;
        }
        // Nothing here is worth losing the other usages for.
        let found = catch_unwind(AssertUnwindSafe(|| with_file(e, &uri, |f| {
            let mut is_it = |at: usize| {
                let n = node_at(f, &(at..at + word.len()))?;
                let n = Some(n).filter(|n| matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral) && n.text() == word)?;
                owners(f, n).into_iter().any(|t| f.checker.get_property_of_type_exported(t, &word).is_some_and(|s| is_one(s, &declared))).then_some(())
            };
            places.into_iter().filter(|(at, _)| is_it(*at).is_some()).map(|(_, l)| l).collect::<Vec<_>>()
        })));
        out.extend(found.ok().and_then(Result::ok).unwrap_or_default());
    }
    Ok(out)
}

fn is_one(s: P<Symbol>, declared: &[Key]) -> bool {
    keys(s).iter().any(|k| declared.contains(k))
}

/// The types whose properties a string is to name.
fn owners(f: &mut File, n: P<Node>) -> Vec<P<Type>> {
    let mut out = Vec::new();
    let Some(p) = n.parent() else { return out };
    if p.kind() == Kind::LiteralType {
        in_type(f, p, &mut out);
        return out;
    }
    let mut wanted = f.checker.get_contextual_type_exported(n, ContextFlags::None);
    match p.kind() {
        Kind::AsExpression | Kind::TypeAssertionExpression | Kind::SatisfiesExpression => {
            wanted = p.type_node().map(|t| f.checker.get_type_from_type_node_exported(t)).or(wanted);
        }
        // `key === "name"`, `"name" in t`
        Kind::BinaryExpression => {
            let b = p.as_binary_expression();
            let (left, right) = (b.left, b.right.get());
            match b.operator_token.kind() {
                Kind::InKeyword if left == n => out.push(f.checker.get_type_at_location(right)),
                Kind::EqualsEqualsToken | Kind::EqualsEqualsEqualsToken | Kind::ExclamationEqualsToken | Kind::ExclamationEqualsEqualsToken => {
                    wanted = Some(declared_type(f, if left == n { right } else { left }));
                }
                _ => {}
            }
        }
        Kind::CaseClause => {
            let of = ast::find_ancestor(p, |a| a.kind() == Kind::SwitchStatement).and_then(|s| s.expression());
            wanted = of.map(|of| declared_type(f, of));
        }
        Kind::CallExpression | Kind::NewExpression => constrained(f, p, n, &mut out),
        Kind::PropertyAssignment if p.name() != Some(n) => {
            let of = p.parent().and_then(|l| f.checker.get_contextual_type_exported(l, ContextFlags::None));
            for s in of.map_or_else(Vec::new, |t| f.checker.get_property_symbols_from_contextual_type(p, t, true)) {
                s.declarations().iter().filter_map(|d| d.type_node()).for_each(|t| written(f, t, &mut out, 0));
            }
        }
        Kind::VariableDeclaration | Kind::Parameter | Kind::PropertyDeclaration if p.initializer() == Some(n) => {
            p.type_node().into_iter().for_each(|t| written(f, t, &mut out, 0));
        }
        Kind::ReturnStatement => {
            let t = ast::get_containing_function(p).and_then(|h| h.type_node());
            t.into_iter().for_each(|t| written(f, t, &mut out, 0));
        }
        _ => {}
    }
    if let Some(alias) = wanted.and_then(|t| t.alias()) {
        alias.symbol().into_iter().flat_map(|s| s.declarations().iter()).filter_map(|d| d.type_node()).for_each(|t| written(f, t, &mut out, 0));
    }
    if let Some(t) = wanted {
        keyed(f, t, &mut out, 0);
    }
    out
}

/// The same by how the type is written: `keyof typeof all` is a plain union to the type checker.
fn written(f: &mut File, t: P<Node>, out: &mut Vec<P<Type>>, depth: usize) {
    if depth > 8 {
        return;
    }
    match t.kind() {
        Kind::TypeOperator => {
            if let Some(of) = key_of(t) {
                out.push(f.checker.get_type_from_type_node_exported(of));
            }
        }
        Kind::ParenthesizedType => t.type_node().into_iter().for_each(|t| written(f, t, out, depth + 1)),
        Kind::UnionType => t.as_union_type_node().types().nodes().iter().for_each(|t| written(f, *t, out, depth + 1)),
        Kind::IntersectionType => t.as_intersection_type_node().types().nodes().iter().for_each(|t| written(f, *t, out, depth + 1)),
        Kind::TypeReference => {
            let symbol = f.checker.get_symbol_at_location_exported(t.as_type_reference_node().type_name).map(|s| f.checker.skip_alias(s));
            let alias = symbol.and_then(|s| s.declarations().iter().copied().find(|d| d.kind() == Kind::TypeAliasDeclaration));
            alias.and_then(|d| d.type_node()).into_iter().for_each(|t| written(f, t, out, depth + 1));
        }
        _ => {}
    }
}

/// The type of a variable before anything was found out about its value.
fn declared_type(f: &mut File, n: P<Node>) -> P<Type> {
    let declared = Some(n).filter(|n| n.kind() == Kind::Identifier).and_then(|n| f.checker.get_symbol_at_location_exported(n)).and_then(|s| s.value_declaration()).and_then(|d| d.type_node());
    match declared {
        Some(t) => f.checker.get_type_from_type_node_exported(t),
        None => f.checker.get_type_at_location(n),
    }
}

/// `keyof T` is a union of names that remembers where they come from.
fn keyed(f: &mut File, t: P<Type>, out: &mut Vec<P<Type>>, depth: usize) {
    if depth > 4 {
        return;
    }
    let flags = t.flags();
    if flags.intersects(TypeFlags::Index) {
        out.extend(t.as_index_type().target());
    } else if flags.intersects(TypeFlags::Union) {
        if let Some(o) = t.as_union_type().origin() {
            keyed(f, o, out, depth + 1);
        }
        for one in t.as_union_type().types().iter().filter(|o| o.flags().intersects(TypeFlags::Index | TypeFlags::TypeParameter)) {
            keyed(f, *one, out, depth + 1);
        }
    } else if flags.intersects(TypeFlags::Intersection) {
        for one in t.as_intersection_type().types() {
            keyed(f, *one, out, depth + 1);
        }
    } else if flags.intersects(TypeFlags::TypeParameter)
        && let Some(c) = f.checker.get_constraint_of_type_parameter_exported(t)
    {
        keyed(f, c, out, depth + 1);
    }
}

/// For an argument of `get<T, K extends keyof T>(from: T, key: K)`: what is given for `from`.
fn constrained(f: &mut File, call: P<Node>, n: P<Node>, out: &mut Vec<P<Type>>) {
    let Some(i) = call.arguments().iter().position(|a| *a == n) else { return };
    let Some(d) = f.checker.get_resolved_signature_exported(call).declaration() else { return };
    let named = |t: P<Node>| (t.kind() == Kind::TypeReference).then(|| t.as_type_reference_node().type_name.text());
    // `key: K` or `...keys: K[]`
    let of = |i: usize| d.parameters().get(i).or(d.parameters().last()).and_then(|p| p.type_node()).map(|t| if t.kind() == Kind::ArrayType { t.as_array_type_node().element_type } else { t });
    let Some(key) = of(i) else { return };
    written(f, key, out, 0);
    let limit = named(key).and_then(|k| d.type_parameters().iter().find(|p| p.name().is_some_and(|n| n.text() == k)).copied()).and_then(|p| p.as_type_parameter_declaration().constraint);
    let Some(from) = limit.or(Some(key)).and_then(key_of).and_then(named) else { return };
    let given: Vec<P<Node>> = call.arguments().iter().enumerate().filter(|(j, _)| of(*j).and_then(named) == Some(from)).map(|(_, a)| *a).collect();
    for g in given {
        out.push(f.checker.get_type_at_location(g));
    }
    let explicit = d.type_parameters().iter().position(|p| p.name().is_some_and(|n| n.text() == from)).and_then(|i| call.type_arguments().get(i).copied());
    out.extend(explicit.map(|t| f.checker.get_type_from_type_node_exported(t)));
}

/// `T` of `keyof T`, also in `keyof T & string`.
fn key_of(t: P<Node>) -> Option<P<Node>> {
    match t.kind() {
        Kind::TypeOperator if t.as_type_operator_node().operator == Kind::KeyOfKeyword => t.type_node(),
        Kind::ParenthesizedType => key_of(t.type_node()?),
        Kind::IntersectionType => t.as_intersection_type_node().types().nodes().iter().find_map(|t| key_of(*t)),
        _ => None,
    }
}

/// `"name"` as a type: an argument for a parameter that is `keyof` another one.
fn in_type(f: &mut File, literal: P<Node>, out: &mut Vec<P<Type>>) {
    let mut n = literal;
    while let Some(p) = n.parent().filter(|p| matches!(p.kind(), Kind::UnionType | Kind::ParenthesizedType)) {
        n = p;
    }
    let Some(p) = n.parent().filter(|p| matches!(p.kind(), Kind::TypeReference | Kind::ExpressionWithTypeArguments)) else { return };
    let given = p.type_arguments();
    let Some(i) = given.iter().position(|a| *a == n) else { return };
    let name = match p.kind() {
        Kind::TypeReference => Some(p.as_type_reference_node().type_name),
        _ => p.expression(),
    };
    let Some(symbol) = name.and_then(|n| f.checker.get_symbol_at_location_exported(n)).map(|s| f.checker.skip_alias(s)) else { return };
    // `Omit` takes any string, `Extract` and `Exclude` anything.
    match (symbol.name(), i) {
        ("Omit", 1) => out.push(f.checker.get_type_from_type_node_exported(given[0])),
        ("Extract" | "Exclude", 1) => {
            let t = f.checker.get_type_from_type_node_exported(given[0]);
            keyed(f, t, out, 0);
        }
        _ => {}
    }
    let generic = |d: &&P<Node>| matches!(d.kind(), Kind::TypeAliasDeclaration | Kind::InterfaceDeclaration) || ast::is_class_like(**d);
    for d in symbol.declarations().iter().filter(generic) {
        let all = d.type_parameters();
        let Some(limit) = all.get(i).and_then(|p| p.as_type_parameter_declaration().constraint) else { continue };
        let Some(of) = key_of(limit) else { continue };
        let j = all.iter().position(|p| of.kind() == Kind::TypeReference && p.name().map(|n| n.text()) == Some(of.as_type_reference_node().type_name.text()));
        match j.and_then(|j| given.get(j)) {
            Some(t) => out.push(f.checker.get_type_from_type_node_exported(*t)),
            None => out.push(f.checker.get_type_from_type_node_exported(of)),
        }
    }
}
