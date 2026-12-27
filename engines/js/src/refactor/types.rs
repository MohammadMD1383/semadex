//! Extract a type into an alias or an interface, after TypeScript 6
//! (`services/refactors/extractType.ts`).

use super::extract::{above, begins_line, first_overload, unique};
use super::scope::{self, Facts, visible};
use super::{Edit, File, Refactoring, Refusal};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node, SymbolFlags};
use tsrs_core::P;

/// `None` when the range is not a type.
pub fn offered(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Option<Vec<Refactoring>> {
    let n = selected(f, range)?;
    let default = unique(f, "NewType", n);
    let name = name.unwrap_or(&default);
    let free = if f.name_is_free(name, &[n]) { Ok(()) } else { Err(format!("`{name}` already means something here")) };
    let parts = free.and_then(|()| parts(f, n));
    let make = |f: &File, keyword: &str| {
        let (statement, parameters) = parts.clone()?;
        let start = f.start(statement);
        let indent = f.indent(start);
        let names: Vec<&str> = parameters.iter().map(|(n, _)| *n).collect();
        let list = |l: Vec<&str>| if l.is_empty() { String::new() } else { format!("<{}>", l.join(", ")) };
        let declared = list(parameters.iter().map(|(_, d)| d.as_str()).collect());
        let code = f.moved(&[n], f.start(n)..f.end(n), indent);
        let text = match keyword {
            "interface" => format!("interface {name}{declared} {code}"),
            _ => format!("type {name}{declared} = {code}{}", f.semi),
        };
        let declaration = if begins_line(f, start) {
            let at = above(f, statement);
            Edit { at: at..at, text: format!("{indent}{text}\n\n") }
        } else {
            Edit { at: start..start, text: format!("{text}{} ", if f.semi.is_empty() { ";" } else { "" }) }
        };
        Ok(vec![declaration, Edit { at: f.start(n)..f.end(n), text: format!("{name}{}", list(names)) }])
    };
    let mut out = vec![Refactoring {
        title: "Extract to type alias".into(),
        kind: "refactor.extract.type",
        id: "type".into(),
        new_name: Some(name.to_owned()),
        outcome: make(f, "type"),
    }];
    if n.kind() == Kind::TypeLiteral {
        out.push(Refactoring {
            title: "Extract to interface".into(),
            kind: "refactor.extract.interface",
            id: "interface".into(),
            new_name: Some(name.to_owned()),
            outcome: make(f, "interface"),
        });
    }
    Some(out)
}

fn selected(f: &File, range: &Range<usize>) -> Option<P<Node>> {
    if f.js {
        return None;
    }
    let picked = &f.text[range.clone()];
    let start = range.start + picked.len() - picked.trim_start().len();
    let end = range.start + picked.trim_end().len();
    if start >= end {
        return None;
    }
    let mut n = f.file.as_node();
    loop {
        if f.start(n) == start && f.end(n) == end && ast::is_type_node(n) && !matches!(n.kind(), Kind::ExpressionWithTypeArguments | Kind::TemplateLiteralTypeSpan) {
            return Some(n);
        }
        n = n.iter_children().into_iter().find(|c| f.start(*c) <= start && f.end(*c) >= end)?;
    }
}

/// The statement the new type goes before, and its type parameters: name and declaration.
type Parts = (P<Node>, Vec<(&'static str, String)>);

fn parts(f: &mut File, n: P<Node>) -> Result<Parts, Refusal> {
    let parent = n.parent().ok_or("this is not part of a statement")?;
    let refusal = match n.kind() {
        Kind::TypePredicate => "a type predicate only works as the return type of a function",
        Kind::RestType | Kind::OptionalType | Kind::NamedTupleMember => "this only works inside a tuple",
        Kind::TypeOperator if n.as_type_operator_node().operator == Kind::UniqueKeyword => "a `unique symbol` has to be declared where it is",
        // `[K in keyof T]` keeps `?` and `readonly` only when `keyof` stands there.
        Kind::TypeOperator if parent.kind() == Kind::TypeParameter && parent.parent().is_some_and(|p| p.kind() == Kind::MappedType) => {
            "the mapped type would lose the `?` and `readonly` of the properties"
        }
        Kind::TypeReference if f.slice(n) == "const" => "`as const` is no type",
        _ => "",
    };
    if !refusal.is_empty() {
        return Err(refusal.into());
    }
    let mut free_infer = false;
    scope::walk(n, &mut |i| {
        let inside = |c: P<Node>| n.pos() <= c.pos() && c.end() <= n.end();
        let owner = |c: P<Node>| c.kind() == Kind::ConditionalType && c.as_conditional_type_node().extends_type.contains(Some(i));
        free_infer |= i.kind() == Kind::InferType && !ast::find_ancestor(i, owner).is_some_and(inside);
        true
    });
    if free_infer {
        return Err("`infer` only works in its conditional type".into());
    }
    let statement = ast::find_ancestor(n, |s| ast::is_statement(s) && s.parent().is_some_and(|p| p.can_have_statements() || matches!(p.kind(), Kind::CaseClause | Kind::DefaultClause)));
    let statement = first_overload(statement.ok_or("there is no place for a type here")?);
    let around = statement.parent().ok_or("there is no place for a type here")?;
    let facts = Facts::of(f, &[n]);
    if facts.this.is_some() {
        return Err("`this` means something else outside".into());
    }
    let mut parameters: Vec<(&str, String)> = Vec::new();
    let mut waiting = vec![(facts, n)];
    // A constraint can name further type parameters.
    while let Some((facts, whole)) = waiting.pop() {
        for u in &facts.uses {
            let name = u.node.text();
            if parameters.iter().any(|(n, _)| *n == name) || visible(f, u.symbol, name, around) {
                continue;
            }
            if scope::declarations(f, u.symbol).any(|d| whole.pos() <= d.pos() && d.end() <= whole.end()) {
                continue;
            }
            let parameter = scope::declarations(f, u.symbol).find(|d| d.kind() == Kind::TypeParameter);
            let Some(d) = parameter.filter(|_| u.symbol.flags().intersects(SymbolFlags::TypeParameter)) else {
                return Err(format!("`{name}` is declared inside the statement and can't be used outside"));
            };
            if u.node.parent() == Some(n) && n.kind() == Kind::TypeReference {
                return Err("this is only a name".into());
            }
            let mut wants: Vec<P<Node>> = d.as_type_parameter_declaration().constraint.into_iter().collect();
            wants.extend(checked(n, name));
            let text = |c: &P<Node>| match c.kind() {
                Kind::UnionType | Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType | Kind::InferType if wants.len() > 1 => format!("({})", f.slice(*c)),
                _ => f.slice(*c).to_owned(),
            };
            let mut all: Vec<String> = wants.iter().map(text).collect();
            // `infer A` in a template is a string.
            if all.is_empty() && d.parent().and_then(|i| i.parent()).is_some_and(|p| p.kind() == Kind::TemplateLiteralTypeSpan) {
                all.push("string".to_owned());
            }
            parameters.push((name, if all.is_empty() { name.to_owned() } else { format!("{name} extends {}", all.join(" & ")) }));
            for c in wants {
                waiting.push((Facts::of(f, &[c]), c));
            }
        }
    }
    Ok((statement, parameters))
}

/// What a type parameter is known to be where `n` stands: `T extends any[] ? T[number] : ..`.
fn checked(n: P<Node>, name: &str) -> Vec<P<Node>> {
    let mut indexed = false;
    scope::walk(n, &mut |i| {
        indexed |= i.kind() == Kind::IndexedAccessType || i.kind() == Kind::TypeReference && !i.type_arguments().is_empty();
        !indexed
    });
    let mut out = Vec::new();
    let mut at = n;
    // Only these can want more than any type.
    while let Some(p) = at.parent().filter(|p| indexed && ast::is_type_node(*p)) {
        if p.kind() == Kind::ConditionalType {
            let c = p.as_conditional_type_node();
            let mut infers = false;
            scope::walk(c.extends_type, &mut |i| {
                infers |= i.kind() == Kind::InferType;
                !infers
            });
            let same = c.check_type.kind() == Kind::TypeReference && c.check_type.type_arguments().is_empty() && c.check_type.as_type_reference_node().type_name.text() == name;
            if c.true_type == at && same && !infers {
                out.push(c.extends_type);
            }
        }
        at = p;
    }
    out
}
