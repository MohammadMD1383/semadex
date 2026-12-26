//! Writes methods that a class inherits: those that it has to have, or one that it wants to change.

use crate::actions::Offer;
use crate::annotation::{self, Spot, Writer};
use crate::extract::unit;
use crate::imports::Source;
use crate::members::{class_at, checked, is_ours, put_in};
use crate::moving::Change;
use crate::names::Names;
use crate::signature::{function_at, is_constant};
use crate::{members, relocate, scopes};
use ruff_db::files::File;
use ruff_python_ast as ast;
use ruff_text_size::{Ranged, TextRange};
use ty_project::ProjectDatabase;
use ty_python_semantic::types::written::{self, Method};

pub const IMPLEMENT: &str = "implement";
pub const OVERRIDE: &str = "override";

type Done = Result<(Change, Option<String>), String>;

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    let mut out = Vec::new();
    if !is_ours(db, file) {
        return out;
    }
    let s = Source::new(db, file);
    let Some(class) = class_at(&s, range) else { return out };
    let has: Vec<String> = scopes::bound(&class.body).into_iter().map(|(n, _)| n).collect();
    let missing = missing(&s, class);
    if !missing.is_empty() {
        let shown = missing.iter().take(6).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
        let more = if missing.len() > 6 { format!(" and {} more", missing.len() - 6) } else { String::new() };
        let title = format!("Implement what `{}` has to have: {shown}{more}", class.name);
        out.push(Offer { what: IMPLEMENT, title, kind: "refactor.rewrite.implement", new_name: None, refused: None });
    }
    let above = members::above(db, &crate::signature::Place { file, name: class.name.range() });
    // The first method of the nearest base stands as an example.
    let example = above.iter().filter(|(n, _)| !matches!(n.as_str(), "Protocol" | "Generic")).find_map(|(_, base)| {
        let t = Source::new(db, base.file);
        let c = class_at(&t, base.name)?;
        let names: Vec<&str> = c.body.iter().filter_map(|b| b.as_function_def_stmt()).map(|f| f.name.as_str()).filter(|n| !has.iter().any(|h| h == n)).collect();
        names.iter().find(|n| **n == "__init__").or_else(|| names.iter().find(|n| !n.starts_with('_'))).or(names.first()).map(|n| n.to_string())
    });
    if let Some(name) = example {
        let title = format!("Override a method that `{}` inherits, such as `{name}`", class.name);
        out.push(Offer { what: OVERRIDE, title, kind: "refactor.rewrite.override", new_name: Some(name), refused: None });
    }
    out
}

/// What the class has to have and doesn't ask of others itself.
fn missing(s: &Source, class: &ast::StmtClassDef) -> Vec<String> {
    let own = scopes::bound(&class.body);
    written::abstract_members(&s.model, class).into_iter().filter(|n| own.iter().all(|(o, _)| o != n)).collect()
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, name: &str) -> Done {
    let s = Source::new(db, file);
    let class = class_at(&s, range).ok_or("no class is defined here")?;
    let all: Vec<String> = if what == IMPLEMENT { missing(&s, class) } else { name.split([',', ' ']).filter(|n| !n.is_empty()).map(str::to_string).collect() };
    if all.is_empty() {
        return Err(if what == IMPLEMENT { "nothing is left to implement".to_string() } else { "say which method".to_string() });
    }
    let names = Names::new(db);
    let mut w = Writer::new(&s, &names);
    let mut code = String::new();
    let mut unknown = Vec::new();
    for n in &all {
        if what == OVERRIDE && scopes::bound(&class.body).iter().any(|(b, _)| b == n) {
            return Err(format!("`{}` has a `{n}` already", class.name));
        }
        if !code.is_empty() {
            code.push('\n');
        }
        match written::inherited(&s.model, class, n) {
            Some(m) => code += &method(&s, &mut w, class, n, &m, what)?,
            None if what == OVERRIDE => return Err(format!("no base of `{}` has a method `{n}`", class.name)),
            None => unknown.push(n.clone()),
        }
    }
    if code.is_empty() {
        return Err(format!("the definition of `{}` can't be read", unknown.join("`, `")));
    }
    let mut change = Change::default();
    let replaced: Vec<&str> = all.iter().map(String::as_str).collect();
    let mut edits = put_in(&s, class, &code, &replaced)?;
    edits.extend(w.imports());
    change.add(db, file, relocate::with_order(&s, edits));
    let note = (!unknown.is_empty()).then(|| format!("not written, because the definition can't be read: `{}`", unknown.join("`, `")));
    Ok((checked(db, file, change)?, note))
}

fn method(s: &Source, w: &mut Writer, class: &ast::StmtClassDef, name: &str, m: &Method, what: &str) -> Result<String, String> {
    let step = unit(s);
    let t = Source::new(s.db, m.file);
    let found = function_at(t.body(), m.at).ok_or("the method is not found")?;
    let is_new = !s.body().iter().any(has_functions);
    let with_types = m.has_types && (is_new || m.file == s.file || annotation::is_typed(s));
    let spot = Spot { at: class.body.last().map_or(class.end(), Ranged::start), is_read: false };
    let mut list: Vec<String> = Vec::new();
    let mut given: Vec<String> = Vec::new();
    if !m.is_static {
        list.push(if m.is_class_method { "cls" } else { "self" }.to_string());
    }
    let mut after_star = false;
    for p in &m.parameters {
        let bare = p.name.trim_start_matches('*');
        if p.is_keyword_only && !after_star {
            list.push("*".to_string());
            after_star = true;
        }
        after_star |= p.name.starts_with('*');
        let ty = p.ty.as_ref().filter(|_| with_types).and_then(|ty| w.text(ty, spot));
        let mut text = p.name.clone();
        if let Some(ty) = &ty {
            text += &format!(": {ty}");
        }
        if p.has_default {
            let default = found.function.parameters.iter().find(|d| d.name().as_str().trim_start_matches('_') == bare.trim_start_matches('_')).and_then(|d| d.default()).map(|d| t.str(d.range()));
            let default = match default {
                None | Some("...") => "None".to_string(),
                Some(d) if is_constant(d) => d.to_string(),
                Some(d) => {
                    let (module, _) = members::module(s.db, &t);
                    let is_name = d.chars().all(|c| c.is_alphanumeric() || c == '_');
                    is_name.then(|| w.needed(&module, d)).flatten().ok_or_else(|| format!("{}: the default of `{bare}`, `{d}`, has no name here", t.place(m.at.start())))?
                }
            };
            text += &if ty.is_some() { format!(" = {default}") } else { format!("={default}") };
        }
        list.push(text);
        given.push(if p.is_keyword_only { format!("{bare}={bare}") } else { p.name.clone() });
    }
    let returns = m.returns.as_ref().filter(|_| with_types).and_then(|r| w.text(r, spot));
    let arrow = returns.as_ref().map(|r| format!(" -> {r}")).unwrap_or_default();
    let head = if m.is_property {
        "@property\n"
    } else if m.is_static {
        "@staticmethod\n"
    } else if m.is_class_method {
        "@classmethod\n"
    } else {
        ""
    };
    let is_abstract = crate::signature::decorators(found.function).any(|(n, _)| n == "abstractmethod");
    let body = if what == IMPLEMENT || is_abstract {
        "raise NotImplementedError".to_string()
    } else {
        let above = match (m.is_static, class.bases()) {
            (false, _) => "super()".to_string(),
            (true, [one]) => s.str(one.range()).to_string(),
            _ => return Err(format!("`{name}` is static, and the class has several bases")),
        };
        let call = if m.is_property { format!("{above}.{name}") } else { format!("{above}.{name}({})", given.join(", ")) };
        let call = if m.is_async { format!("await {call}") } else { call };
        let gives_nothing = name == "__init__" || m.returns.as_ref().is_some_and(|r| *r == ["None"]);
        if gives_nothing { call } else { format!("return {call}") }
    };
    Ok(format!("{head}{}def {name}({}){arrow}:\n{step}{body}\n", if m.is_async { "async " } else { "" }, list.join(", ")))
}

fn has_functions(b: &ast::Stmt) -> bool {
    match b {
        ast::Stmt::FunctionDef(_) => true,
        ast::Stmt::ClassDef(c) => c.body.iter().any(has_functions),
        _ => false,
    }
}
