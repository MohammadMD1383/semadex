//! Joins overloads into one signature. TypeScript 6 (`convertOverloadListToSingleSignature.ts`)
//! always writes a union of argument lists. Where the overloads differ in what can be left out at the
//! end, or in the type of one parameter, there is something easier to read.

use super::extract::above;
use super::fixes::at;
use super::project::removal;
use super::{Edit, File, Refactoring, Refusal};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_core::P;

pub fn offered(f: &mut File, range: &Range<usize>) -> Option<Refactoring> {
    let n = at(f, range)?;
    let one = ast::find_ancestor(n, |n| ast::is_function_like(n) || ast::is_statement(n))?;
    // In its head, not in its body.
    if one.body().is_some_and(|b| f.start(b) <= range.start) {
        return None;
    }
    let all = overloads(f, one)?;
    Some(Refactoring {
        title: format!("Join {} overloads into one signature", all.len()),
        kind: "refactor.rewrite.function.overloadList",
        id: "join-overloads".into(),
        new_name: None,
        outcome: joined(f, &all),
    })
}

/// The overloads that a signature is one of, without the implementation.
fn overloads(f: &File, one: P<Node>) -> Option<Vec<P<Node>>> {
    let kinds = [Kind::FunctionDeclaration, Kind::MethodDeclaration, Kind::MethodSignature, Kind::CallSignature, Kind::ConstructSignature, Kind::Constructor];
    if f.js || !kinds.contains(&one.kind()) {
        return None;
    }
    let all = one.symbol()?.declarations();
    if all.iter().any(|d| d.kind() != one.kind() || d.parent() != one.parent()) {
        return None;
    }
    let all: Vec<P<Node>> = all.iter().copied().filter(|d| d.body().is_none()).collect();
    (all.len() > 1).then_some(all)
}

fn tidy(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Clone, PartialEq)]
struct Parameter {
    name: String,
    /// Empty where none is written.
    ty: String,
    optional: bool,
    rest: bool,
}

impl Parameter {
    fn text(&self) -> String {
        let ty = if self.ty.is_empty() { String::new() } else { format!(": {}", self.ty) };
        format!("{}{}{}{ty}", if self.rest { "..." } else { "" }, self.name, if self.optional { "?" } else { "" })
    }
}

fn joined(f: &mut File, all: &[P<Node>]) -> Result<Vec<Edit>, Refusal> {
    let mut lists: Vec<Vec<Parameter>> = Vec::new();
    // What comes before and after the parameters.
    let around = |n: P<Node>| {
        let types = n.type_parameters().iter().map(|t| tidy(f.slice(*t))).collect::<Vec<_>>();
        let modifiers = n.modifiers().map_or_else(Vec::new, |m| m.nodes().iter().map(|m| f.slice(*m)).collect());
        (types, modifiers, n.type_node().map(|t| tidy(f.slice(t))))
    };
    for d in all {
        let line = f.line(f.start(*d));
        let (types, modifiers, result) = around(*d);
        let first = around(all[0]);
        if result != first.2 {
            return Err(format!("line {line} returns something else"));
        }
        if types != first.0 || modifiers != first.1 {
            return Err(format!("line {line} has other type parameters or modifiers"));
        }
        let list = d.parameters().iter().map(|p| {
            let of = p.as_parameter_declaration();
            if p.modifiers().is_some() {
                return None;
            }
            Some(Parameter { name: tidy(f.slice(p.name()?)), ty: p.type_node().map_or_else(String::new, |t| f.slice(t).to_owned()), optional: of.question_token.get().is_some(), rest: of.dot_dot_dot_token().is_some() })
        });
        lists.push(list.collect::<Option<_>>().ok_or_else(|| format!("a parameter on line {line} is more than that"))?);
    }
    let list = shorter(&lists).or_else(|| one_type(&lists)).map_or_else(|| in_lists(&lists), Ok)?;
    let first = all[0];
    let own = first.parameters();
    let mut edits: Vec<Edit> = all[1..].iter().map(|d| removal(f, *d)).collect();
    let range = match (own.first(), own.last()) {
        (Some(a), Some(b)) => {
            let (from, to) = (f.start(*a), f.end(*b));
            // `...args` takes no comma after it, and one list needs no lines of its own.
            let before = f.text[..from].trim_end();
            let after = f.text[to..].trim_start();
            let after = after.strip_prefix(',').unwrap_or(after).trim_start();
            if before.ends_with('(') && after.starts_with(')') { before.len()..f.text.len() - after.len() } else { from..to }
        }
        _ => {
            let from = first.type_parameters().last().or(first.name().as_ref()).map_or(f.start(first), |n| f.end(*n));
            let open = from + f.text[from..f.end(first)].find('(').ok_or("its parameters have no start")? + 1;
            open..open
        }
    };
    edits.push(Edit { at: range, text: list });
    edits.extend(comments(f, all));
    edits.sort_by_key(|e| e.at.start);
    // Two that stand next to each other can both want the empty line between them.
    for i in 1..edits.len() {
        let end = edits[i - 1].at.end;
        edits[i].at.start = edits[i].at.start.max(end);
    }
    Ok(edits)
}

/// `f(a)` and `f(a, b)`: `f(a, b?)`.
fn shorter(lists: &[Vec<Parameter>]) -> Option<String> {
    let longest = lists.iter().max_by_key(|l| l.len())?;
    let least = lists.iter().map(Vec::len).min()?;
    let follows = lists.iter().all(|l| longest.starts_with(l)) && (least..longest.len()).all(|n| lists.iter().any(|l| l.len() == n));
    let made = longest.iter().enumerate().map(|(i, p)| Parameter { optional: p.optional || i >= least && !p.rest, ..p.clone() });
    follows.then(|| made.map(|p| p.text()).collect::<Vec<_>>().join(", "))
}

/// `f(a: string)` and `f(a: number)`: `f(a: string | number)`.
fn one_type(lists: &[Vec<Parameter>]) -> Option<String> {
    let first = &lists[0];
    let alike = |a: &Parameter, b: &Parameter| a.name == b.name && a.optional == b.optional && a.rest == b.rest;
    if lists.iter().any(|l| l.len() != first.len() || l.iter().zip(first).any(|(a, b)| !alike(a, b))) {
        return None;
    }
    let differ: Vec<usize> = (0..first.len()).filter(|i| lists.iter().any(|l| l[*i].ty != first[*i].ty)).collect();
    let mut made = first.clone();
    if let [i] = differ[..] {
        let mut types: Vec<String> = Vec::new();
        for l in lists {
            let ty = &l[i].ty;
            if ty.is_empty() || l[i].rest {
                return None;
            }
            let ty = if ty.contains("=>") || ty.contains('?') || ty.contains(" extends ") { format!("({ty})") } else { ty.clone() };
            if !types.contains(&ty) {
                types.push(ty);
            }
        }
        made[i].ty = types.join(" | ");
    } else if !differ.is_empty() {
        return None;
    }
    Some(made.iter().map(Parameter::text).collect::<Vec<_>>().join(", "))
}

/// `...args: [a: string] | [b: number, c: number]`
fn in_lists(lists: &[Vec<Parameter>]) -> Result<String, Refusal> {
    let mut all: Vec<String> = Vec::new();
    for l in lists {
        if l.iter().any(|p| p.name == "this") {
            return Err("it has a `this` parameter, which can't be part of a list".into());
        }
        let named = l.iter().all(|p| super::is_identifier(&p.name));
        let one = l.iter().map(|p| {
            let ty = if p.ty.is_empty() { if p.rest { "any[]" } else { "any" } } else { &p.ty };
            match named {
                true => Parameter { ty: ty.to_owned(), ..p.clone() }.text(),
                false if p.rest => format!("...{ty}"),
                false if p.optional => format!("({ty})?"),
                false => ty.to_owned(),
            }
        });
        let one = format!("[{}]", one.collect::<Vec<_>>().join(", "));
        if !all.contains(&one) {
            all.push(one);
        }
    }
    Ok(format!("...args: {}", all.join(" | ")))
}

/// One comment with what the comments of all say.
fn comments(f: &File, all: &[P<Node>]) -> Option<Edit> {
    let of = |d: P<Node>| {
        let (from, to) = (above(f, d), f.start(d));
        (from..to, f.text[from..to].trim())
    };
    let (range, first) = of(all[0]);
    let mut texts: Vec<&str> = Vec::new();
    for t in std::iter::once(first).chain(all[1..].iter().map(|d| of(*d).1)) {
        if !t.is_empty() && !texts.contains(&t) {
            texts.push(t);
        }
    }
    if texts.len() < 2 && !first.is_empty() || texts.is_empty() {
        return None;
    }
    let indent = f.indent(f.start(all[0]));
    let block = |t: &str| t.starts_with("/**") && t.matches("/*").count() == 1;
    let made = if texts.iter().all(|t| block(t)) {
        let inner = texts.iter().map(|t| {
            let lines = t.trim_start_matches("/**").trim_end_matches("*/").lines().map(|l| l.trim().strip_prefix('*').unwrap_or(l.trim()).trim_end().to_owned());
            let lines: Vec<String> = lines.collect();
            let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
            let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(start, |i| i + 1);
            lines[start..end].iter().map(|l| if l.is_empty() { format!("{indent} *") } else { format!("{indent} * {}", l.trim_start()) }).collect::<Vec<_>>().join("\n")
        });
        format!("/**\n{}\n{indent} */", inner.collect::<Vec<_>>().join(&format!("\n{indent} *\n")))
    } else {
        texts.join(&format!("\n{indent}"))
    };
    Some(Edit { at: range, text: format!("{indent}{made}\n{indent}") })
}
