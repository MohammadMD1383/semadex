//! Supertypes and subtypes, which tsrs does not offer. tsrs resolves the names; the syntax tree
//! says which of them stand in an `extends` or `implements` clause.

use crate::{Answer, Engine, text};
use oxc_allocator::Allocator;
use oxc_ast::ast::{BindingPattern, Class, Expression, TSInterfaceDeclaration, TSTypeName, VariableDeclarator};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::scope::ScopeFlags;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const CLASS: u8 = 5;
const INTERFACE: u8 = 11;

#[derive(Debug)]
struct Type {
    kind: u8,
    name: Span,
    whole: Span,
    /// The name of each type it extends or implements; for `a.b.C` that of `C`.
    parents: Vec<Span>,
}

#[derive(Default)]
struct Types {
    found: Vec<Type>,
    /// The variable whose initializer comes next, which names a class expression.
    variable: Option<Span>,
}

fn last_name(e: &Expression) -> Option<Span> {
    match e.without_parentheses() {
        Expression::Identifier(i) => Some(i.span),
        Expression::StaticMemberExpression(m) => Some(m.property.span),
        // `extends Mixin(Base)`: the class it is built from is the best answer there is.
        Expression::CallExpression(c) => {
            c.arguments.iter().rev().filter_map(|a| a.as_expression()).find_map(last_name).or_else(|| last_name(&c.callee))
        }
        _ => None,
    }
}

fn type_name(t: &TSTypeName) -> Span {
    match t {
        TSTypeName::QualifiedName(q) => q.right.span,
        t => t.span(),
    }
}

impl<'a> Visit<'a> for Types {
    fn visit_variable_declarator(&mut self, v: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(Expression::ClassExpression(_))) = (&v.id, &v.init) {
            self.variable = Some(id.span);
        }
        walk::walk_variable_declarator(self, v);
    }

    fn visit_class(&mut self, c: &Class<'a>) {
        let variable = self.variable.take();
        if let Some(name) = variable.or(c.id.as_ref().map(|i| i.span)) {
            let mut parents: Vec<Span> = c.heritage.as_ref().and_then(|h| last_name(&h.expression)).into_iter().collect();
            parents.extend(c.implements.iter().map(|i| type_name(&i.expression)));
            self.found.push(Type { kind: CLASS, name, whole: c.span, parents });
        }
        walk::walk_class(self, c);
    }

    fn visit_ts_interface_declaration(&mut self, i: &TSInterfaceDeclaration<'a>) {
        let parents = i.extends.iter().map(|h| type_name(&h.type_name)).collect();
        self.found.push(Type { kind: INTERFACE, name: i.id.span, whole: i.span, parents });
        walk::walk_ts_interface_declaration(self, i);
    }

    fn visit_function(&mut self, f: &oxc_ast::ast::Function<'a>, flags: ScopeFlags) {
        self.variable = None;
        walk::walk_function(self, f, flags);
    }
}

fn types_in(uri: &str, source: &str) -> Vec<Type> {
    let kind = if crate::flow::is_translated(source) { SourceType::tsx() } else { SourceType::from_path(uri).unwrap_or_else(|_| SourceType::tsx()) };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, kind).parse();
    let mut types = Types::default();
    types.visit_program(&parsed.program);
    types.found
}

fn item(uri: &str, source: &str, t: &Type) -> Value {
    json!({
        "name": &source[t.name.start as usize..t.name.end as usize], "kind": t.kind, "uri": uri,
        "range": text::range(source, t.whole.start as usize, t.whole.end as usize),
        "selectionRange": text::range(source, t.name.start as usize, t.name.end as usize),
    })
}

fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        Value::Null => Vec::new(),
        v => vec![v],
    }
}

/// The classes and interfaces declared where the name at a position is defined.
fn declarations(e: &Engine, uri: &str, position: Value) -> Result<Vec<Value>, Value> {
    let found = e.ask("textDocument/definition", json!({"textDocument": {"uri": uri}, "position": position}))?;
    let mut out: Vec<Value> = Vec::new();
    for l in list(found) {
        let Some(u) = l["uri"].as_str() else { continue };
        let Some(source) = e.text(u) else { continue };
        let at = text::offset(&source, &l["range"]["start"]) as u32;
        let types = types_in(u, &source);
        if let Some(t) = types.iter().find(|t| t.name.start <= at && at < t.name.end.max(t.name.start + 1)) {
            let i = item(u, &source, t);
            if !out.contains(&i) {
                out.push(i);
            }
        }
    }
    Ok(out)
}

pub fn prepare(e: &Engine, p: &Value) -> Answer {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    declarations(e, uri, p["position"].clone()).map(Value::Array)
}

fn unique(items: Vec<Value>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for i in items {
        if !out.iter().any(|o| o["uri"] == i["uri"] && o["selectionRange"] == i["selectionRange"]) {
            out.push(i);
        }
    }
    Value::Array(out)
}

pub fn supertypes(e: &Engine, i: &Value) -> Answer {
    let uri = i["uri"].as_str().unwrap_or("");
    let Some(source) = e.text(uri) else { return Ok(json!([])) };
    let at = text::offset(&source, &i["selectionRange"]["start"]) as u32;
    let mut out = Vec::new();
    for t in types_in(uri, &source).iter().filter(|t| t.name.start == at) {
        for p in &t.parents {
            out.extend(declarations(e, uri, text::position(&source, p.start as usize))?);
        }
    }
    Ok(unique(out))
}

pub fn subtypes(e: &Engine, i: &Value) -> Answer {
    let uri = i["uri"].as_str().unwrap_or("");
    let at = json!({"textDocument": {"uri": uri}, "position": i["selectionRange"]["start"], "context": {"includeDeclaration": false}});
    e.load_projects_around(&at);
    let mut by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for mut r in list(e.ask("textDocument/references", at)?) {
        if let Some(u) = r["uri"].as_str().map(str::to_owned) {
            by_file.entry(u).or_default().push(r["range"]["start"].take());
        }
    }
    let mut out = Vec::new();
    for (u, starts) in by_file {
        let Some(source) = e.text(&u) else { continue };
        let starts: Vec<u32> = starts.iter().map(|s| text::offset(&source, s) as u32).collect();
        for t in types_in(&u, &source) {
            if t.parents.iter().any(|p| starts.contains(&p.start)) {
                out.push(item(&u, &source, &t));
            }
        }
    }
    Ok(unique(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heritage_clauses_are_read_and_type_arguments_are_not() {
        let s = "class A<T> extends ns.B<C> implements D, m.E<F> {}\n\
                 interface G extends H<A<I>>, J {}\n\
                 const K = class extends mix(L) {}\n\
                 export default class extends M {}\n\
                 function f() { return class N extends (O) {} }";
        let of = |sp: &Span| &s[sp.start as usize..sp.end as usize];
        let found: Vec<(&str, Vec<&str>)> = types_in("x.ts", s).iter().map(|t| (of(&t.name), t.parents.iter().map(of).collect())).collect();
        assert_eq!(found, [("A", vec!["B", "D", "E"]), ("G", vec!["H", "J"]), ("K", vec!["L"]), ("N", vec!["O"])]);
    }
}
