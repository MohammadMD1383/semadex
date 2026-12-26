//! Turns one kind of code into another: a method into a function and back, a yes into a no, a class
//! into a dataclass.

use crate::actions::Offer;
use crate::extract::{self, around, indent_of};
use crate::imports::{self, Edits, Source, is_docstring};
use crate::inline::{shifted_with, whole_lines, without_function, without_import};
use crate::members::{self, Members, checked, class_at, is_ours, module};
use crate::moving::Change;
use crate::signature::{self, Place, decorators, family, function_at, has_types, unknown_receivers};
use crate::{relocate, rename, scopes, shape, text};
use ruff_db::files::File;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::token::{TokenKind, parenthesized_range};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, CmpOp, Expr, ExprRef, PythonVersion, Stmt};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::types::certainty;

pub const FUNCTION: &str = "method to function";
pub const METHOD: &str = "function to method";
pub const INVERT: &str = "invert boolean";
pub const DATACLASS: &str = "to dataclass";
pub const OBJECT: &str = "parameter object";
pub const ALIAS: &str = "type alias";

type Done = Result<(Change, Option<String>), String>;

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    let mut out = Vec::new();
    if !is_ours(db, file) {
        return out;
    }
    let s = Source::new(db, file);
    let mut offer = |what, title: String, kind, new_name: Option<String>| out.push(Offer { what, title, kind, new_name, refused: None });
    if let Some(f) = with_parameters(&s, range) {
        let name = f.function.name.as_str();
        if name == "__init__" || !(name.starts_with("__") && name.ends_with("__")) {
            let of = if name == "__init__" { f.class.map_or("", |c| c.name.as_str()) } else { name };
            if grouped(&f, range).len() > 1 {
                offer(OBJECT, format!("Put the parameters of `{name}` into one object, a dataclass"), "refactor.rewrite.object", Some(format!("{}Args", pascal(of))));
            }
        }
    }
    if let Some(f) = function_at(s.body(), signature::chosen(&s, range)) {
        let name = f.function.name.as_str();
        let is_special = name.starts_with("__") && name.ends_with("__");
        let is_top = s.body().iter().any(|b| b.range() == f.function.range());
        if !is_special && f.class.is_some() {
            offer(FUNCTION, format!("Turn the method `{name}` into a function"), "refactor.rewrite.function", Some(name.to_string()));
        }
        if is_top && f.function.decorator_list.is_empty() && first_of(f.function).is_some() {
            let class = first_of(f.function).and_then(|p| p.annotation()).map(|a| s.str(a.range()).trim_matches(['"', '\'']).to_string());
            offer(METHOD, format!("Turn `{name}` into a method of the class of its first parameter"), "refactor.rewrite.method", Some(class.unwrap_or_else(|| "Class".to_string())));
        }
        if !is_special && gives_bools(&s, f.function) {
            offer(INVERT, format!("Invert `{name}`: it answers the opposite, under a new name"), "refactor.rewrite.invert", Some(opposite(name)));
        }
    }
    if let Some(a) = annotation_at(&s, range).filter(|a| a.is_subscript_expr() || a.is_bin_op_expr()) {
        offer(ALIAS, format!("Give the type `{}` a name", s.str(a.range())), "refactor.extract.alias", Some("Alias".to_string()));
    }
    if let Some(class) = class_at(&s, range)
        && class.decorator_list.is_empty()
        && class.body.iter().any(|b| matches!(b, Stmt::FunctionDef(f) if f.name.as_str() == "__init__"))
    {
        offer(DATACLASS, format!("Turn `{}` into a dataclass", class.name), "refactor.rewrite.dataclass", None);
    }
    out
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, name: &str) -> Done {
    let s = Source::new(db, file);
    match what {
        FUNCTION => to_function(db, &s, range, name),
        METHOD => to_method(db, &s, range, name),
        INVERT => invert(db, &s, range, name),
        OBJECT => to_object(db, &s, range, name),
        ALIAS => to_alias(db, &s, range, name),
        _ => to_dataclass(db, &s, range),
    }
}

/// The first parameter, where a call can give it by its place.
fn first_of(f: &ast::StmtFunctionDef) -> Option<&ast::ParameterWithDefault> {
    f.parameters.posonlyargs.first().or_else(|| f.parameters.args.first()).filter(|p| p.default.is_none())
}

/// Everything around a place, the innermost first.
pub fn nodes<'a>(s: &'a Source, at: TextRange) -> Vec<AnyNodeRef<'a>> {
    covering_node(s.parsed.syntax().into(), at).ancestors().collect()
}

/// A name with what stands in front of it: `a.b.name`.
fn read_at<'a>(all: &[AnyNodeRef<'a>], at: TextRange) -> Option<(usize, ExprRef<'a>)> {
    let i = all.iter().position(|n| n.is_expression())?;
    match all.get(i + 1) {
        Some(AnyNodeRef::ExprAttribute(a)) if a.attr.range() == at => Some((i + 1, ExprRef::Attribute(a))),
        _ => Some((i, all[i].as_expr_ref()?)),
    }
}

pub fn call_of<'a>(s: &'a Source, at: TextRange) -> Option<(&'a ast::ExprCall, Vec<AnyNodeRef<'a>>)> {
    let all = nodes(s, at);
    let (i, read) = read_at(&all, at)?;
    let Some(AnyNodeRef::ExprCall(c)) = all.get(i + 1) else { return None };
    (c.func.range() == read.range()).then(|| (*c, all[i + 1..].to_vec()))
}

fn is_import(s: &Source, at: TextRange) -> bool {
    nodes(s, at).iter().any(|n| matches!(n, AnyNodeRef::Alias(_)))
}

/// With its own parentheses.
fn outer(s: &Source, e: &Expr, parent: AnyNodeRef) -> TextRange {
    parenthesized_range(ExprRef::from(e), parent, s.parsed.tokens(s.db)).unwrap_or(e.range())
}

/// Insertions at one place become one, since the same one twice would count once.
pub fn merged(edits: Edits) -> Edits {
    let mut out: Edits = Vec::new();
    for (r, t) in edits {
        match out.iter_mut().find(|(o, _)| *o == r && r.is_empty()) {
            Some((_, all)) => all.push_str(&t),
            None => out.push((r, t)),
        }
    }
    relocate::sorted(out)
}

pub type ByFile = FxHashMap<File, Vec<TextRange>>;

/// Where a function is used, by file, without its definition.
pub fn uses_of(db: &ProjectDatabase, at: &Place) -> (ByFile, FxHashSet<(File, TextRange)>) {
    let mut by_file: FxHashMap<File, Vec<TextRange>> = FxHashMap::default();
    let mut known = FxHashSet::default();
    for r in ty_ide::find_references(db, db.program_file(at.file), at.name.start(), true).into_iter().flatten() {
        if known.insert((r.file(), r.range())) && !(r.file() == at.file && r.range() == at.name) {
            by_file.entry(r.file()).or_default().push(r.range());
        }
    }
    (by_file, known)
}

fn refuse_new(s: &Source, name: &str) -> Result<(), String> {
    if !is_identifier(name) {
        return Err(format!("`{name}` is not a name"));
    }
    if is_python_builtin(name, 14, false) {
        return Err(format!("`{name}` is built into Python; choose another name"));
    }
    match scopes::bound(s.body()).iter().find(|(n, _)| n == name) {
        Some((_, at)) => Err(format!("{}: there is a `{name}` already; choose another name", s.place(at.start()))),
        None => Ok(()),
    }
}

/// A variable of the function around that hides a name of the module.
fn refuse_hidden(t: &Source, at: TextRange, name: &str) -> Result<(), String> {
    let hidden = around(t, at).is_some_and(|a| a.inner.contains(name) || extract::variables(&a.functions).contains(name));
    if hidden { Err(format!("{}: `{name}` means something else there", t.place(at.start()))) } else { Ok(()) }
}

/// The names that a function reads from the module, and those that only its class body has.
fn refuse_class_names(s: &Source, class: &ast::StmtClassDef, f: &ast::StmtFunctionDef) -> Result<(), String> {
    let own: FxHashSet<String> = scopes::bound(&class.body).into_iter().map(|(n, _)| n).collect();
    let code = [Stmt::FunctionDef(f.clone())];
    match scopes::free(&code, s.text.as_str()).into_iter().find(|x| own.contains(&x.name) && (!x.is_late || x.is_type) && !f.body.iter().any(|b| b.range().contains_range(x.range))) {
        Some(x) => Err(format!("{}: `{}` belongs to the class", s.place(x.range.start()), x.name)),
        None => Ok(()),
    }
}

/// The places where the first parameter is read, where it can get another name.
fn renamed(s: &Source, f: &ast::StmtFunctionDef, old: &str, new: &str) -> Option<Edits> {
    struct Names<'n>(&'n str, bool);
    impl<'a> SourceOrderVisitor<'a> for Names<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.1 |= match node {
                AnyNodeRef::ExprName(n) => n.id.as_str() == self.0,
                AnyNodeRef::Parameter(p) => p.name.as_str() == self.0,
                AnyNodeRef::Keyword(_) => false,
                _ => false,
            };
            TraversalSignal::Traverse
        }
    }
    let mut taken = Names(new, false);
    taken.visit_stmt(&Stmt::FunctionDef(f.clone()));
    if taken.1 || scopes::bound(&f.body).iter().any(|(n, _)| n == old) || s.str(f.range()).contains(&format!("{{{old}=")) {
        return None;
    }
    Some(scopes::free(&f.body, s.text.as_str()).into_iter().filter(|x| x.name == old).map(|x| (x.range, new.to_string())).collect())
}

fn is_static(f: &ast::StmtFunctionDef) -> bool {
    decorators(f).any(|(n, _)| n == "staticmethod")
}

fn to_function(db: &ProjectDatabase, s: &Source, range: TextRange, new: &str) -> Done {
    let found = function_at(s.body(), signature::chosen(s, range)).ok_or("no method is defined here")?;
    let (f, class) = (found.function, found.class.ok_or("this is not a method")?);
    let old = f.name.as_str();
    let new = if new.is_empty() { old } else { new };
    if !s.body().iter().any(|b| b.range() == class.range()) {
        return Err(format!("`{}` is inside of other code", class.name));
    }
    let is_static = is_static(f);
    if let Some((n, at)) = decorators(f).find(|(n, _)| *n != "staticmethod") {
        return Err(format!("{}: `{n}` makes something else of it than a method", s.place(at.start())));
    }
    refuse_new(s, new)?;
    if family(db, s, &found)?.members.len() > 1 {
        return Err(format!("`{old}` has overrides, so the class decides which one runs"));
    }
    let all = Members { class, all: vec![class.body.iter().find(|b| b.range() == f.range()).ok_or("the method is not found")?] };
    members::refuse_bound(s, all.all[0], true)?;
    refuse_class_names(s, class, f)?;
    let own = Place { file: s.file, name: f.name.range() };
    let (uses, known) = uses_of(db, &own);
    if let Some(place) = unknown_receivers(db, old, &known).first() {
        return Err(format!("{place}: this may call it, but the type before `.{old}` is unknown"));
    }
    let mut change = Change::default();
    let mut here: Edits = vec![(f.name.range(), new.to_string())];
    if !is_static {
        let first = first_of(f).ok_or_else(|| format!("`{old}` has no parameter for its object"))?;
        let name = first.name().as_str();
        let wish = relocate::snake(&class.name);
        let wish = if wish == new || is_python_builtin(&wish, 14, false) || !is_identifier(&wish) { name.to_string() } else { wish };
        let given = first.annotation().is_none() && has_types(f);
        let (now, reads) = match renamed(s, f, name, &wish) {
            Some(reads) => (wish, reads),
            None => (name.to_string(), vec![]),
        };
        here.push((first.parameter.name.range(), if given { format!("{now}: {}", class.name) } else { now }));
        here.extend(reads);
    }
    for d in &f.decorator_list {
        here.push((TextRange::new(s.line_start(d.start()), s.line_end(d.end())), String::new()));
    }
    let bring = |t: &Source| {
        let ((from, from_init), (to, to_init)) = (module(db, s), module(db, t));
        relocate::bring((s, &from, from_init), (t, &to, to_init), &[new])
    };
    for (file, ranges) in &uses {
        let t = Source::new(db, *file);
        let mut edits: Edits = Vec::new();
        for r in ranges {
            let Some((call, _)) = call_of(&t, *r) else {
                return Err(format!("{}: `{old}` is not called there but handed on", t.place(r.start())));
            };
            let Expr::Attribute(read) = &*call.func else {
                return Err(format!("{}: `{old}` is reached in a way that can't be rewritten", t.place(r.start())));
            };
            refuse_hidden(&t, call.range(), new)?;
            let open = call.arguments.start() + TextSize::new(1);
            let object = outer(&t, &read.value, read.into());
            let is_class = certainty::is_class(&t.model, &read.value);
            if t.str(read.value.range()).starts_with("super(") {
                return Err(format!("{}: it is called through `super()`", t.place(r.start())));
            }
            if is_static || is_class {
                if !matches!(&*read.value, Expr::Name(_)) && !is_path(&read.value) {
                    return Err(format!("{}: `{}` would not run any more", t.place(r.start()), t.str(read.value.range())));
                }
                edits.push((TextRange::new(call.start(), call.func.end()), new.to_string()));
                continue;
            }
            let gap = TextRange::new(object.end(), open);
            if t.str(gap).contains('#') {
                return Err(format!("{}: a comment would be lost", t.place(gap.start())));
            }
            let is_alone = call.arguments.is_empty();
            edits.push((TextRange::empty(call.start()), format!("{new}(")));
            if let [Expr::Generator(g)] = &*call.arguments.args
                && !g.parenthesized
            {
                edits.push((gap, ", (".to_string()));
                edits.push((TextRange::empty(call.arguments.end() - TextSize::new(1)), ")".to_string()));
            } else if is_alone {
                edits.push((TextRange::new(gap.start(), call.end()), ")".to_string()));
            } else {
                edits.push((gap, ", ".to_string()));
            }
        }
        if *file == s.file {
            here.extend(edits);
        } else {
            let is_test = text::disk_path(db, *file).and_then(|p| p.file_stem()).is_some_and(|n| n.starts_with("test") || n.ends_with("_test") || n == "conftest");
            if is_test && new.starts_with("test") {
                return Err(format!("{}: pytest would take `{new}` for a test there; choose another name", t.place(ranges[0].start())));
            }
            edits.extend(bring(&t)?);
            change.add(db, *file, relocate::with_order(&t, merged(edits)));
        }
    }
    let here = merged(here);
    let cut = members::cut(s, &all)?;
    let lines = cut.regions[0];
    let indent = indent_of(s, f.start()).unwrap_or("");
    let (inner, mut edits): (Edits, Edits) = here.into_iter().partition(|(r, _)| lines.contains_range(*r));
    refuse_long(s, &inner)?;
    let code = shifted_with(s, TextRange::new(lines.start() + text::size(indent.len()), lines.end()), indent, &inner).replace('\u{1}', "");
    let gone = members::without(s, &all, &cut.regions);
    let end = s.line_end(class.end()).max(gone.iter().map(|(r, _)| r.end()).max().unwrap_or_default().min(s.line_end(class.end())));
    let has_break = s.str(TextRange::new(class.end(), end)).ends_with('\n');
    edits.extend(gone);
    edits.push((TextRange::empty(end), format!("{}\n\n{}\n", if has_break { "" } else { "\n" }, code.trim())));
    change.add(db, s.file, joined(edits));
    Ok((checked(db, s.file, change)?, None))
}

/// An edit that ends beyond the place of the next one takes that one in.
fn joined(edits: Edits) -> Edits {
    let mut out: Edits = Vec::new();
    for (r, t) in relocate::sorted(edits) {
        match out.last_mut() {
            Some((last, text)) if last.end() > r.start() || last.end() == r.start() && !last.is_empty() && r.is_empty() => {
                *last = TextRange::new(last.start(), last.end().max(r.end()));
                text.push_str(&t);
            }
            _ => out.push((r, t)),
        }
    }
    out
}

/// `shifted_with` changes one line at a time.
fn refuse_long(s: &Source, edits: &Edits) -> Result<(), String> {
    match edits.iter().find(|(r, _)| s.str(*r).trim_end_matches('\n').contains('\n')) {
        Some((r, _)) => Err(format!("{}: a call inside of it goes over more than one line", s.place(r.start()))),
        None => Ok(()),
    }
}

/// `a.b.C`, which does nothing when it is read.
fn is_path(e: &Expr) -> bool {
    match e {
        Expr::Name(_) => true,
        Expr::Attribute(a) => is_path(&a.value),
        _ => false,
    }
}

/// The class that a name of the module leads to.
fn class_named(db: &ProjectDatabase, s: &Source, name: &str) -> Result<Place, String> {
    let none = || format!("`{name}` is not a class that {} has or imports; name the class", module(db, s).0);
    let (_, at) = scopes::bound(s.body()).into_iter().find(|(n, _)| n == name).ok_or_else(none)?;
    let targets = ty_ide::goto_definition(db, db.program_file(s.file), at.start()).ok_or_else(none)?;
    let place = targets.value.into_iter().map(|t| Place { file: t.file(), name: t.focus_range() }).next().ok_or_else(none)?;
    let t = Source::new(db, place.file);
    class_at(&t, place.name).ok_or_else(none)?;
    if !is_ours(db, place.file) {
        return Err(format!("`{name}` is not part of the project"));
    }
    Ok(place)
}

fn to_method(db: &ProjectDatabase, s: &Source, range: TextRange, class: &str) -> Done {
    let found = function_at(s.body(), signature::chosen(s, range)).ok_or("no function is defined here")?;
    let f = found.function;
    let name = f.name.as_str();
    let first = first_of(f).ok_or("it has no first parameter that every call gives")?;
    let place = class_named(db, s, class)?;
    let t = Source::new(db, place.file);
    let target = class_at(&t, place.name).ok_or("the class is not found")?;
    if members::given_with_bases(db, &place).contains(name) {
        return Err(format!("`{class}` has a `{name}` already"));
    }
    let mut below = members::below(db, &place);
    let mut seen: Vec<(File, TextRange)> = Vec::new();
    while let Some((title, p)) = below.pop() {
        if seen.contains(&(p.file, p.name)) {
            continue;
        }
        seen.push((p.file, p.name));
        let u = Source::new(db, p.file);
        if class_at(&u, p.name).is_some_and(|c| members::given(c).contains(name)) {
            return Err(format!("`{title}`, a subclass, has a `{name}` already"));
        }
        below.extend(members::below(db, &p));
    }
    if s.body().iter().any(|b| relocate::listed(b).contains(&name)) {
        return Err(format!("`{name}` stands in `__all__`"));
    }
    let old = first.name().as_str();
    let reads = if old == "self" { vec![] } else { renamed(s, f, old, "self").ok_or_else(|| format!("`{old}` gets another value, or there is a `self` already"))? };
    let mut inner: Edits = vec![(first.range(), "self".to_string())];
    inner.extend(reads);

    // Annotations are read while the class is made, when it doesn't exist yet.
    let top = t.body().iter().position(|b| b.range().contains_range(target.range()));
    let top = top.ok_or("the class is not found")?;
    let is_same_file = s.file == t.file;
    let has_future = crate::certain::annotations_wait(db, t.file);
    let before: FxHashSet<String> = scopes::bound(&t.body()[..top]).into_iter().map(|(n, _)| n).collect();
    let after: FxHashSet<String> = scopes::bound(&t.body()[top..]).into_iter().map(|(n, _)| n).collect();
    let code = [Stmt::FunctionDef(f.clone())];
    let frees = scopes::free(&code, s.text.as_str());
    let mut names: Vec<String> = Vec::new();
    for x in frees.iter().filter(|x| !first.range().contains_range(x.range)) {
        let is_later = after.contains(&x.name) && !before.contains(&x.name);
        let is_head = !f.body.iter().any(|b| b.range().contains_range(x.range));
        if is_later && is_head && x.name != name {
            let all = f.parameters.iter().filter_map(|p| p.annotation()).chain(f.returns.as_deref());
            match all.into_iter().find(|a| a.range().contains_range(x.range)) {
                Some(_) if has_future => {}
                Some(a) if !s.str(a.range()).contains(['"', '\'', '\n']) => inner.push((a.range(), format!("\"{}\"", s.str(a.range())))),
                _ => return Err(format!("{}: `{}` is defined below `{class}`", s.place(x.range.start()), x.name)),
            }
        }
        if !names.contains(&x.name) && x.name != name && x.name != class {
            names.push(x.name.clone());
        }
    }
    inner.sort_by_key(|(r, _)| (r.start(), r.end()));
    inner.dedup();

    let own = Place { file: s.file, name: f.name.range() };
    let (uses, _) = uses_of(db, &own);
    let mut change = Change::default();
    let mut here: Edits = Vec::new();
    let mut unsure: Vec<String> = Vec::new();
    for (file, ranges) in &uses {
        let u = Source::new(db, *file);
        let mut edits: Edits = Vec::new();
        for r in ranges {
            if is_import(&u, *r) {
                edits.extend(without_import(&u, *r, name)?);
                continue;
            }
            let Some((call, _)) = call_of(&u, *r) else {
                return Err(format!("{}: `{name}` is not called there but handed on", u.place(r.start())));
            };
            let (value, start) = match (call.arguments.args.first(), call.arguments.keywords.first()) {
                (Some(a), _) if !a.is_starred_expr() => (a, outer(&u, a, (&call.arguments).into()).start()),
                (None, Some(k)) if k.arg.as_ref().is_some_and(|n| n.as_str() == old) => (&k.value, k.start()),
                _ => return Err(format!("{}: the first argument does not come first there", u.place(r.start()))),
            };
            match certainty::classes(&u.model, value) {
                Some(all) if all.iter().all(|c| c.iter().any(|(f, n)| *f == place.file && n.as_str() == target.name.as_str())) => {}
                Some(_) => return Err(format!("{}: `{}` is not always a `{class}`", u.place(value.start()), u.str(value.range()))),
                None => unsure.push(u.place(value.start())),
            }
            let whole = outer(&u, value, (&call.arguments).into());
            let close = call.arguments.end() - TextSize::new(1);
            let next = call.arguments.args.get(1).map(Ranged::start).into_iter().chain(call.arguments.keywords.iter().map(Ranged::start).filter(|k| *k > start)).min();
            let next = match next {
                // Back to a parenthesis that belongs to it.
                Some(n) => {
                    let between = u.str(TextRange::new(whole.end(), n));
                    whole.end() + text::size(between.find('(').unwrap_or(between.len()))
                }
                None => close,
            };
            let gaps = [TextRange::new(call.start(), whole.start()), TextRange::new(whole.end(), next)];
            if let Some(g) = gaps.iter().find(|g| u.str(**g).contains('#')) {
                return Err(format!("{}: a comment would be lost", u.place(g.start())));
            }
            let is_tight = whole != value.range() || matches!(value, Expr::Name(_) | Expr::Attribute(_) | Expr::Call(_) | Expr::Subscript(_) | Expr::StringLiteral(_) | Expr::List(_) | Expr::Dict(_));
            edits.push((gaps[0], if is_tight { "" } else { "(" }.to_string()));
            edits.push((gaps[1], format!("{}.{name}(", if is_tight { "" } else { ")" })));
        }
        if *file == s.file { here.extend(edits) } else { change.add(db, *file, merged(edits)) }
    }
    let region = f.range();
    let (within, mut edits): (Edits, Edits) = here.into_iter().partition(|(r, _)| region.contains_range(*r));
    inner.extend(within);
    let inner = merged(inner);
    refuse_long(s, &inner)?;
    let statement = s.body().iter().find(|b| b.range() == f.range()).ok_or("the function is not found")?;
    let above = s.body().iter().rev().find(|b| b.end() <= f.start());
    let lines = whole_lines(s, statement, above)?;
    let code = shifted_with(s, lines, "", &inner).replace('\u{1}', "");
    let new = members::put_in(&t, target, &format!("{}\n", code.trim_end()), &[name])?;
    edits.push(without_function(s, f)?);
    if is_same_file {
        edits.extend(new);
    } else {
        let known: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
        if let Some(n) = names.iter().find(|n| !known.contains(*n) && !is_python_builtin(n, 14, false)) {
            return Err(format!("`{n}` only exists in {}", module(db, s).0));
        }
        if has_relative_import(&f.body) {
            return Err("it has a relative import inside".to_string());
        }
        let wanted: Vec<&str> = names.iter().map(String::as_str).filter(|n| known.contains(*n)).collect();
        let ((from, from_init), (to, to_init)) = (module(db, s), module(db, &t));
        let mut all = relocate::bring((s, &from, from_init), (&t, &to, to_init), &wanted)?;
        all.extend(new);
        // Calls there were changed too.
        all.extend(change.take(t.file));
        change.add(db, t.file, relocate::with_order(&t, all));
    }
    change.add(db, s.file, joined(merged(edits)));
    let note = (!unsure.is_empty()).then(|| {
        let more = if unsure.len() > 8 { format!(" and {} more", unsure.len() - 8) } else { String::new() };
        format!("changed, though it is unknown whether the object is a `{class}`: {}{more}", unsure[..unsure.len().min(8)].join(", "))
    });
    Ok((checked(db, s.file, change)?, note))
}

fn has_relative_import(body: &[Stmt]) -> bool {
    struct Finder(bool);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.0 |= matches!(node, AnyNodeRef::StmtImportFrom(i) if i.level > 0);
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(false);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.0
}

/// A name for the opposite, as a proposal.
fn opposite(name: &str) -> String {
    if let Some(rest) = name.strip_prefix('_') {
        return format!("_{}", opposite(rest));
    }
    for (yes, no) in [("is_not_", "is_"), ("is_", "is_not_"), ("has_no_", "has_"), ("has_", "has_no_"), ("not_", ""), ("can_", "cannot_"), ("should_", "should_not_")] {
        if let Some(rest) = name.strip_prefix(yes) {
            return format!("{no}{rest}");
        }
    }
    format!("not_{name}")
}

/// The values that a function returns itself.
fn returned(f: &ast::StmtFunctionDef) -> Vec<&ast::StmtReturn> {
    struct Finder<'a>(Vec<&'a ast::StmtReturn>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) | AnyNodeRef::ExprLambda(_) => return TraversalSignal::Skip,
                AnyNodeRef::StmtReturn(r) => self.0.push(r),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut v = Finder(vec![]);
    f.body.iter().for_each(|b| v.visit_stmt(b));
    v.0
}

/// Whether the code never gets past its end.
fn ends(body: &[Stmt]) -> bool {
    match body.last() {
        Some(Stmt::Return(_) | Stmt::Raise(_)) => true,
        Some(Stmt::If(i)) => ends(&i.body) && i.elif_else_clauses.iter().all(|c| ends(&c.body)) && i.elif_else_clauses.last().is_some_and(|c| c.test.is_none()),
        Some(Stmt::With(w)) => ends(&w.body),
        Some(Stmt::Try(t)) => {
            let handlers = t.handlers.iter().filter_map(|h| h.as_except_handler()).all(|h| ends(&h.body));
            ends(&t.finalbody) || handlers && (ends(&t.body) || ends(&t.orelse))
        }
        Some(Stmt::While(w)) => matches!(&*w.test, Expr::BooleanLiteral(b) if b.value) && !has_break(&w.body),
        _ => false,
    }
}

fn has_break(body: &[Stmt]) -> bool {
    struct Finder(bool);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.0 |= matches!(node, AnyNodeRef::StmtBreak(_));
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(false);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.0
}

/// Whether it always answers `True` or `False`.
fn gives_bools(s: &Source, f: &ast::StmtFunctionDef) -> bool {
    let all = returned(f);
    !all.is_empty() && ends(&f.body) && all.iter().all(|r| r.value.as_ref().is_some_and(|v| certainty::is_bool(&s.model, v)))
}

/// Puts `not` in front of a value, in parentheses where it needs them.
fn negated(s: &Source, at: TextRange) -> Result<Edits, String> {
    let around = nodes(s, at).into_iter().take_while(|n| !n.is_statement()).filter(|n| n.is_expression()).last();
    let all = around.ok_or("the code around is not found")?.range();
    let start = (at.start() - all.start()).to_usize() + 1;
    let is_safe = shape::fitted(&format!("({})", s.str(all)), start..start + at.len().to_usize(), &format!("not {}", s.str(at))).starts_with("not");
    Ok(if is_safe {
        vec![(TextRange::empty(at.start()), "not ".to_string())]
    } else {
        vec![(TextRange::empty(at.start()), "(not ".to_string()), (TextRange::empty(at.end()), ")".to_string())]
    })
}

/// Makes the opposite of a value that is a bool.
fn opposite_of(s: &Source, e: &Expr) -> Edits {
    match e {
        Expr::BooleanLiteral(b) => vec![(b.range(), if b.value { "False" } else { "True" }.to_string())],
        Expr::UnaryOp(u) if u.op == ast::UnaryOp::Not && certainty::is_bool(&s.model, &u.operand) => {
            vec![(TextRange::new(u.start(), outer(s, &u.operand, u.into()).start()), String::new())]
        }
        Expr::Compare(c) if c.ops.len() == 1 && !matches!(c.ops[0], CmpOp::Lt | CmpOp::LtE | CmpOp::Gt | CmpOp::GtE) => {
            let gap = TextRange::new(outer(s, &c.operands[0], c.into()).end(), outer(s, &c.operands[1], c.into()).start());
            let (old, new) = match c.ops[0] {
                CmpOp::Eq => ("==", "!="),
                CmpOp::NotEq => ("!=", "=="),
                CmpOp::Is => ("is", "is not"),
                CmpOp::IsNot => ("is not", "is"),
                CmpOp::In => ("in", "not in"),
                _ => ("not in", "in"),
            };
            match s.str(gap).find(old) {
                Some(i) => vec![(TextRange::at(gap.start() + text::size(i), text::size(old.len())), new.to_string())],
                None => around_with_not(e),
            }
        }
        _ => around_with_not(e),
    }
}

fn around_with_not(e: &Expr) -> Edits {
    if matches!(e, Expr::BoolOp(_) | Expr::If(_) | Expr::Named(_) | Expr::Lambda(_)) {
        vec![(TextRange::empty(e.start()), "not (".to_string()), (TextRange::empty(e.end()), ")".to_string())]
    } else {
        vec![(TextRange::empty(e.start()), "not ".to_string())]
    }
}

fn invert(db: &ProjectDatabase, s: &Source, range: TextRange, new: &str) -> Done {
    let found = function_at(s.body(), signature::chosen(s, range)).ok_or("no function is defined here")?;
    let old = found.function.name.to_string();
    if new.is_empty() || new == old {
        return Err("it needs another name, because it answers the opposite".to_string());
    }
    let all = family(db, s, &found)?;
    let (mut change, note) = rename::done(db, s.file, found.function.name.start(), new)?;
    if note.is_some_and(|n| n.contains("the type before")) {
        let (_, known) = uses_of(db, &all.members[0]);
        let place = unknown_receivers(db, &old, &known);
        return Err(format!("{}: this may call it, but the type before `.{old}` is unknown", place.first().map_or("elsewhere", String::as_str)));
    }
    let mut uses: FxHashMap<File, FxHashSet<TextRange>> = FxHashMap::default();
    let mut is_property = false;
    let mut values: Vec<(File, TextRange)> = Vec::new();
    for m in &all.members {
        for (f, ranges) in uses_of(db, m).0 {
            uses.entry(f).or_default().extend(ranges.into_iter().filter(|r| !all.members.iter().any(|m| m.file == f && m.name == *r)));
        }
        let t = Source::new(db, m.file);
        let f = function_at(t.body(), m.name).ok_or("an override is not found")?.function;
        for (n, at) in decorators(f) {
            match n {
                "property" | "cached_property" => is_property = true,
                "staticmethod" | "classmethod" | "abstractmethod" | "override" | "final" | "cache" | "lru_cache" => {}
                _ => return Err(format!("{}: `{n}` makes something else of it", t.place(at.start()))),
            }
        }
        let is_empty = returned(f).is_empty() && f.body.iter().all(|b| is_docstring(b) || matches!(b, Stmt::Pass(_) | Stmt::Raise(_)) || matches!(b, Stmt::Expr(e) if e.value.is_ellipsis_literal_expr()));
        if !is_empty && !gives_bools(&t, f) {
            return Err(format!("{}: it doesn't always return `True` or `False` there", t.place(f.name.start())));
        }
        values.extend(returned(f).into_iter().filter_map(|r| r.value.as_ref()).map(|v| (m.file, v.range())));
    }
    let is_async = found.function.is_async;
    let mut by_file: FxHashMap<File, Edits> = FxHashMap::default();
    for (file, ranges) in &uses {
        let t = Source::new(db, *file);
        let mut edits: Edits = Vec::new();
        for r in ranges {
            let around = nodes(&t, *r);
            if is_import(&t, *r) {
                continue;
            }
            // `"name"` in a string of `getattr` or `patch`.
            let handed_on = || format!("{}: `{old}` is not called there but handed on", t.place(r.start()));
            let (mut i, read) = read_at(&around, *r).ok_or_else(handed_on)?;
            if !is_property {
                match around.get(i + 1) {
                    Some(AnyNodeRef::ExprCall(c)) if c.func.range() == read.range() => i += 1,
                    _ => return Err(handed_on()),
                }
            } else if matches!(read, ExprRef::Attribute(a) if !a.ctx.is_load()) {
                return Err(format!("{}: `{old}` is set there", t.place(r.start())));
            }
            if is_async {
                match around.get(i + 1) {
                    Some(AnyNodeRef::ExprAwait(_)) => i += 1,
                    _ => return Err(format!("{}: it is not awaited there", t.place(r.start()))),
                }
            }
            let site = around[i].range();
            let not = match around.get(i + 1) {
                Some(AnyNodeRef::ExprUnaryOp(u)) if u.op == ast::UnaryOp::Not => Some(*u),
                _ => None,
            };
            // `return other_one()` stays as it is, since both turn round.
            let whole = not.map_or(site, Ranged::range);
            if let Some(n) = values.iter().position(|v| *v == (*file, whole)) {
                values.remove(n);
                continue;
            }
            match not {
                Some(u) => edits.push((TextRange::new(u.start(), outer(&t, &u.operand, u.into()).start()), String::new())),
                // Nobody looks at the answer.
                None if matches!(around.get(i + 1), Some(AnyNodeRef::StmtExpr(_))) => {}
                None => edits.extend(negated(&t, site)?),
            }
        }
        by_file.insert(*file, edits);
    }
    for (file, at) in values {
        let t = Source::new(db, file);
        let value = nodes(&t, at).into_iter().find_map(|n| match n {
            AnyNodeRef::StmtReturn(r) => r.value.as_deref().filter(|v| v.range() == at),
            _ => None,
        });
        // Around what changed inside of it: the first at its start, the last at its end.
        let (closing, opening): (Edits, Edits) = opposite_of(&t, value.ok_or("a returned value is not found")?).into_iter().partition(|(_, t)| t == ")");
        let edits = by_file.entry(file).or_default();
        edits.splice(0..0, opening);
        edits.extend(closing);
    }
    for (file, edits) in by_file {
        change.add(db, file, merged(edits));
    }
    Ok((change, None))
}

/// What a dataclass has of one parameter.
struct Field {
    name: String,
    annotation: String,
    default: Option<String>,
    is_keyword: bool,
}

/// A default that all objects can share.
fn is_plain(d: &Expr) -> bool {
    matches!(d, Expr::Name(_) | Expr::Attribute(_) | Expr::Tuple(_) | Expr::UnaryOp(_)) || d.is_literal_expr()
}

/// The type of a default, where it says all.
fn guessed(default: &Expr) -> Option<String> {
    match default {
        Expr::StringLiteral(_) => Some("str".to_string()),
        Expr::BooleanLiteral(_) => Some("bool".to_string()),
        _ => None,
    }
}

/// The fields as code, and what they need from `dataclasses`.
fn field_lines(fields: &[Field], indent: &str) -> (String, Vec<&'static str>) {
    let mut lines = String::new();
    let mut needs = vec!["dataclass"];
    for f in fields {
        if f.is_keyword && needs.len() == 1 {
            needs.insert(0, "KW_ONLY");
            lines.push_str(&format!("{indent}_: KW_ONLY\n"));
        }
        let default = f.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
        lines.push_str(&format!("{indent}{}: {}{default}\n", f.name, f.annotation));
    }
    (lines, needs)
}

fn field_imports(s: &Source, fields: &[Field], needs: Vec<&str>) -> Result<Edits, String> {
    let any = if fields.iter().any(|f| f.annotation == "Any") { vec!["Any"] } else { vec![] };
    imported(s, &[("dataclasses", needs), ("typing", any)])
}

/// Imports of these names, as far as they are missing.
fn imported(s: &Source, all: &[(&str, Vec<&str>)]) -> Result<Edits, String> {
    let bound = scopes::bound(s.body());
    let mut wanted: Vec<String> = Vec::new();
    for (from, names) in all {
        let missing: Vec<&str> = names.iter().copied().filter(|n| !bound.iter().any(|(b, _)| b == n)).collect();
        if let Some(odd) = names.iter().filter(|n| !missing.contains(n)).find(|n| !is_from(s, from, n)) {
            return Err(format!("`{odd}` means something else in this module"));
        }
        if !missing.is_empty() {
            wanted.push(format!("from {from} import {}", missing.join(", ")));
        }
    }
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let (at, mut text) = imports::add_imports(s, &wanted);
    if text.ends_with("\n\n") {
        text.push('\n');
    }
    Ok(vec![(at, text)])
}

fn to_dataclass(db: &ProjectDatabase, s: &Source, range: TextRange) -> Done {
    let class = class_at(s, range).ok_or("no class is defined here")?;
    let title = class.name.as_str();
    let inits: Vec<(usize, &ast::StmtFunctionDef)> = class.body.iter().enumerate().filter_map(|(i, b)| Some((i, b.as_function_def_stmt()?))).filter(|(_, f)| f.name.as_str() == "__init__").collect();
    let [(at, init)] = inits.as_slice() else { return Err(format!("`{title}` has not exactly one `__init__`")) };
    let at_init = |r: TextSize, why: &str| Err(format!("{}: {why}", s.place(r)));
    if let Some(d) = init.decorator_list.first() {
        return at_init(d.start(), "`__init__` has a decorator");
    }
    if class.arguments.as_ref().is_some_and(|a| !a.keywords.is_empty()) {
        return Err(format!("`{title}` has a metaclass or other keywords"));
    }
    let own = Place { file: s.file, name: class.name.range() };
    let bases = class.arguments.as_ref().map_or(0, |a| a.args.len());
    let above = members::above(db, &own);
    if above.iter().filter(|(n, _)| n != "object").count() < bases {
        return Err("a base class is unknown".to_string());
    }
    for (n, p) in above.iter().filter(|(n, _)| n != "object" && n != "Generic") {
        if !is_ours(db, p.file) && n != "ABC" {
            return Err(format!("its base `{n}` is not part of the project"));
        }
        let t = Source::new(db, p.file);
        if let Some(d) = class_at(&t, p.name).and_then(|c| c.decorator_list.first()) {
            return Err(format!("{}: its base `{n}` has a decorator", t.place(d.start())));
        }
    }
    let p = &init.parameters;
    if let Some(odd) = p.vararg.as_ref().or(p.kwarg.as_ref()) {
        return at_init(odd.start(), &format!("`{}` takes any number of values", odd.name));
    }
    if p.posonlyargs.len() > 1 {
        return at_init(p.start(), "a dataclass has no parameters that are given by their place only");
    }
    let mut parameters = p.posonlyargs.iter().chain(&p.args).map(|p| (p, false)).chain(p.kwonlyargs.iter().map(|p| (p, true)));
    let me = parameters.next().ok_or("`__init__` has no `self`")?.0.name().to_string();
    // `self.name = name`, for each of them.
    let mut set: FxHashMap<&str, (usize, Option<&Expr>)> = FxHashMap::default();
    for (i, b) in init.body.iter().enumerate() {
        let (target, value, annotation) = match b {
            Stmt::Assign(a) if a.targets.len() == 1 => (&a.targets[0], Some(&*a.value), None),
            Stmt::AnnAssign(a) => (&*a.target, a.value.as_deref(), Some(&*a.annotation)),
            _ => continue,
        };
        if let (Expr::Attribute(t), Some(Expr::Name(v))) = (target, value)
            && matches!(&*t.value, Expr::Name(n) if n.id.as_str() == me)
            && t.attr.as_str() == v.id.as_str()
        {
            set.entry(t.attr.as_str()).or_insert((i, annotation));
        }
    }
    let taken: FxHashSet<String> = scopes::bound(&class.body).into_iter().map(|(n, _)| n).collect();
    let inherited: FxHashSet<String> = above.iter().filter(|(n, _)| n != "object").flat_map(|(_, p)| members::given_with_bases(db, p)).collect();
    let mut fields: Vec<Field> = Vec::new();
    let mut used: Vec<usize> = Vec::new();
    for (p, is_keyword) in parameters {
        let name = p.name().as_str();
        let Some((i, annotation)) = set.get(name) else {
            return at_init(p.start(), &format!("`{name}` is not kept as `self.{name}`"));
        };
        if taken.contains(name) {
            return at_init(p.start(), &format!("the class has a `{name}` of its own"));
        }
        used.push(*i);
        let default = p.default.as_deref();
        if let Some(d) = default.filter(|d| !is_plain(d)) {
            return at_init(d.start(), "a dataclass would share or refuse this default");
        }
        let annotation = p.annotation().or(*annotation).map(|a| s.str(a.range()).to_string());
        let annotation = annotation.or_else(|| guessed(default?));
        if annotation.as_ref().is_some_and(|a| a.contains('\n')) {
            return at_init(p.start(), "its annotation goes over more than one line");
        }
        fields.push(Field { name: name.to_string(), annotation: annotation.unwrap_or_else(|| "Any".to_string()), default: default.map(|d| s.str(d.range()).to_string()), is_keyword });
    }
    if fields.is_empty() {
        return Err(format!("`__init__` of `{title}` takes nothing"));
    }
    for b in &class.body {
        match b {
            Stmt::AnnAssign(a) if !s.str(a.annotation.range()).contains("ClassVar") => return at_init(a.start(), "this would become a field too"),
            Stmt::Assign(a) if a.targets.iter().any(|t| matches!(t, Expr::Name(n) if n.id == "__slots__")) => return at_init(a.start(), "`__slots__` and fields with defaults exclude each other"),
            _ => {}
        }
    }
    let rest: Vec<&Stmt> = init.body.iter().enumerate().filter(|(i, _)| !used.contains(i)).map(|(_, b)| b).collect();
    let last = used.iter().max().copied().unwrap_or(0);
    let region = TextRange::new(init.start(), s.line_end(init.end()));
    let keeps = !rest.is_empty() && !(rest.len() == 1 && is_docstring(rest[0]));
    if let Some(b) = init.body[..last].iter().enumerate().find(|(i, _)| !used.contains(i)).map(|(_, b)| b).filter(|b| !is_docstring(b)) {
        return at_init(b.start(), "this runs before all values are kept");
    }
    if is_docstring(&init.body[0]) {
        return at_init(init.body[0].start(), "`__init__` has documentation that would be lost");
    }
    let end = if keeps { s.line_start(rest[0].start()) } else { region.end() };
    let start_of_rest = if keeps { init.body[last].end() } else { region.end() };
    if let Some(i) = s.str(TextRange::new(init.start(), start_of_rest.max(init.body[last].end()))).find('#') {
        return at_init(init.start() + text::size(i), "a comment would be lost");
    }
    let indent = indent_of(s, init.start()).ok_or("`__init__` shares its line with other code")?;
    let (lines, needs) = field_lines(&fields, indent);
    let mut edits: Edits = Vec::new();
    let mut after = String::new();
    if keeps {
        let names: FxHashSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        let code: Vec<Stmt> = rest.iter().map(|b| (*b).clone()).collect();
        if let Some((n, r)) = scopes::bound(&code).into_iter().find(|(n, _)| names.contains(n.as_str())) {
            return at_init(r.start(), &format!("`{n}` gets another value"));
        }
        for x in scopes::free(&code, s.text.as_str()).into_iter().filter(|x| names.contains(x.name.as_str())) {
            edits.push((x.range, format!("{me}.{}", x.name)));
        }
        let result = if has_types(init) { " -> None" } else { "" };
        after = format!("{indent}def __post_init__({me}){result}:\n");
    }
    // Fields go where a reader looks for them: below the documentation of the class.
    let head = class.body.iter().find(|b| !is_docstring(b)).ok_or("the class is empty")?;
    let is_first = head.range() == init.range();
    let from = s.line_start(init.start());
    if is_first {
        let has_more = keeps || class.body.len() > at + 1;
        let (range, gap) = if keeps { (TextRange::new(from, end), "\n") } else {
            let all = relocate::without_gap(s, TextRange::new(from, end));
            if has_more { (all, "\n") } else { (TextRange::new(from, end), "") }
        };
        edits.push((range, format!("{lines}{gap}{after}")));
    } else {
        let before = class.body.iter().rev().find(|b| b.end() <= head.start());
        let top = whole_lines(s, head, before)?.start();
        edits.push((TextRange::empty(top), format!("{lines}\n")));
        if keeps {
            edits.push((TextRange::new(from, end), after));
        } else {
            let m = Members { class, all: vec![&class.body[*at]] };
            let lines = whole_lines(s, &class.body[*at], class.body.iter().rev().find(|b| b.end() <= init.start()))?;
            edits.extend(members::without(s, &m, &[lines]));
        }
    }
    let home = indent_of(s, class.start()).ok_or("the class shares its line with other code")?;
    // A base may show itself in its own way, which the dataclass would replace.
    let quiet = if inherited.contains("__repr__") { ", repr=False" } else { "" };
    edits.push((TextRange::empty(class.start()), format!("@dataclass(eq=False{quiet})\n{home}")));
    // Before the decorator, where both are at the start of the file.
    edits.splice(0..0, field_imports(s, &fields, needs)?);
    let mut change = Change::default();
    change.add(db, s.file, relocate::with_order(s, relocate::sorted(edits)));
    Ok((change, Some("Objects are compared by identity as before (`eq=False`). Take that out if two with the same values should be equal.".to_string())))
}

/// Whether the module has this name from there.
fn is_from(s: &Source, module: &str, name: &str) -> bool {
    s.body().iter().any(|b| matches!(b, Stmt::ImportFrom(i) if i.module.as_ref().is_some_and(|m| m == module) && i.names.iter().any(|a| a.name.as_str() == name && a.asname.is_none())))
}

pub fn pascal(name: &str) -> String {
    name.split('_').filter(|p| !p.is_empty()).map(|p| p[..1].to_uppercase() + &p[1..]).collect()
}

/// The parameters that go into one object: the selected ones, else all that have a name of their own.
fn grouped<'a>(f: &signature::Found<'a>, range: TextRange) -> Vec<(&'a ast::ParameterWithDefault, bool)> {
    let p = &f.function.parameters;
    let is_method = signature::is_method(f);
    let own = usize::from(is_method && p.posonlyargs.is_empty());
    let all: Vec<_> = p.args.iter().skip(own).map(|p| (p, false)).chain(p.kwonlyargs.iter().map(|p| (p, true))).collect();
    let chosen: Vec<_> = all.iter().copied().filter(|(p, _)| range.contains_range(p.parameter.name.range())).collect();
    if chosen.len() > 1 && !range.contains_range(f.function.name.range()) { chosen } else { all }
}

/// The function at a place, or the one that has the selected parameters.
fn with_parameters<'a>(s: &'a Source, range: TextRange) -> Option<signature::Found<'a>> {
    let around = nodes(s, range).into_iter().find_map(|n| match n {
        AnyNodeRef::Parameters(p) if !range.is_empty() => Some(p.range()),
        _ => None,
    });
    let owner = around.and_then(|p| nodes(s, p).into_iter().find_map(|n| match n {
        AnyNodeRef::StmtFunctionDef(f) => Some(f.name.range()),
        _ => None,
    }));
    function_at(s.body(), owner.unwrap_or_else(|| signature::chosen(s, range)))
}

fn to_object(db: &ProjectDatabase, s: &Source, range: TextRange, title: &str) -> Done {
    let found = with_parameters(s, range).ok_or("no function is defined here")?;
    let f = found.function;
    let name = f.name.as_str();
    let at = |r: TextSize, why: &str| Err(format!("{}: {why}", s.place(r)));
    refuse_new(s, title)?;
    if let Some((n, r)) = decorators(f).find(|(n, _)| !matches!(*n, "staticmethod" | "classmethod" | "contextmanager" | "asynccontextmanager")) {
        return at(r.start(), &format!("`{n}` may call it with the old arguments"));
    }
    let family = family(db, s, &found)?;
    if family.members.len() > 1 {
        return Err(format!("`{name}` has overrides, which take the same parameters"));
    }
    let chosen = grouped(&found, range);
    let p = &f.parameters;
    let (Some(first), Some(last)) = (chosen.first(), chosen.last()) else { return Err("it has no parameters to put together".to_string()) };
    let region = TextRange::new(first.0.start(), last.0.end());
    if let Some(v) = p.vararg.as_ref().filter(|v| region.contains_range(v.range())) {
        return at(v.start(), &format!("`{}` stands between them", v.name));
    }
    let is_mixed = !first.1 && last.1;
    if is_mixed && p.kwonlyargs.iter().any(|k| !region.contains_range(k.range())) {
        return Err("some are only given by name, and others of these stay".to_string());
    }
    if let Some(b) = p.args.iter().chain(&p.posonlyargs).find(|b| !first.1 && b.default.is_some() && b.end() <= region.start()) {
        return at(b.start(), &format!("`{}` has a default, and the object behind it would have none", b.name()));
    }
    if let Some(i) = s.str(region).find('#') {
        return at(region.start() + text::size(i), "a comment would be lost");
    }
    if let Some(r) = extract::does(&extract::Selected::Statements(&f.body)).reads_locals {
        return at(r.start(), "it looks at its own variables by name");
    }
    let whole = Stmt::FunctionDef(f.clone());
    let used: FxHashSet<String> = scopes::free(&f.body, s.text.as_str()).into_iter().map(|x| x.name).chain(scopes::bound(&f.body).into_iter().map(|(n, _)| n)).chain(p.iter().map(|p| p.name().to_string())).collect();
    let object = ["args", "options", "parameters", "given"].into_iter().find(|n| !used.contains(*n) && !s.str(whole.range()).contains(&format!("{n} =")));
    let object = object.ok_or("`args`, `options` and `parameters` are all taken in it")?;

    // The class stands in front of the code that has the function.
    let top = s.body().iter().position(|b| b.range().contains_range(f.range())).ok_or("the function is not found")?;
    let has_future = crate::certain::annotations_wait(db, s.file);
    let before: FxHashSet<String> = scopes::bound(&s.body()[..top]).into_iter().map(|(n, _)| n).collect();
    let module_names: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
    let mut here: Edits = Vec::new();
    let mut fields: Vec<Field> = Vec::new();
    for (p, is_keyword) in &chosen {
        let field = p.name().as_str();
        if let Some(d) = p.default.as_deref().filter(|d| !is_plain(d)) {
            return at(d.start(), "a dataclass would share or refuse this default");
        }
        if field.starts_with("__") {
            return at(p.start(), "a name like this means something else in a class");
        }
        let mut annotation = p.annotation().map(|a| s.str(a.range()).to_string());
        for (e, is_type) in p.annotation().map(|a| (a, true)).into_iter().chain(p.default.as_deref().map(|d| (d, false))) {
            for x in scopes::free_in(e, s.text.as_str()) {
                if before.contains(&x.name) || !module_names.contains(&x.name) && is_python_builtin(&x.name, 14, false) || is_type && has_future && module_names.contains(&x.name) {
                    continue;
                }
                if !is_type || !module_names.contains(&x.name) {
                    return at(x.range.start(), &format!("`{}` does not exist outside of it", x.name));
                }
                annotation = annotation.map(|a| if a.contains(['"', '\'']) { a } else { format!("\"{a}\"") });
            }
        }
        if annotation.as_ref().is_some_and(|a| a.contains('\n')) {
            return at(p.start(), "its annotation goes over more than one line");
        }
        if scopes::declared_outside(&f.body).iter().any(|(n, _)| n == field) {
            return at(p.start(), &format!("`{field}` gets another value"));
        }
        let Some(reads) = renamed(s, f, field, &format!("{object}.{field}")) else {
            return at(p.start(), &format!("`{field}` gets another value"));
        };
        here.extend(reads);
        fields.push(Field {
            name: field.to_string(),
            annotation: annotation.or_else(|| guessed(p.default.as_deref()?)).unwrap_or_else(|| "Any".to_string()),
            default: p.default.as_deref().map(|d| s.str(d.range()).to_string()),
            is_keyword: *is_keyword && is_mixed,
        });
    }
    here.push((region, format!("{object}: {title}")));

    let me = Place { file: s.file, name: f.name.range() };
    let (mut uses, known) = uses_of(db, &me);
    if let Some(place) = unknown_receivers(db, name, &known).first().filter(|_| found.class.is_some() && name != "__init__") {
        return Err(format!("{place}: this may call it, but the type before `.{name}` is unknown"));
    }
    let mut builds: FxHashSet<(File, TextRange)> = FxHashSet::default();
    for c in &family.built {
        let made = signature::own_constructions(db, c).into_iter().map(|r| (c.file, r));
        for (file, r) in uses_of(db, c).0.into_iter().flat_map(|(f, all)| all.into_iter().map(move |r| (f, r))).chain(made) {
            if builds.insert((file, r)) {
                uses.entry(file).or_default().push(r);
            }
        }
    }
    let has_receiver = signature::is_method(&found);
    let is_class_method = decorators(f).any(|(n, _)| n == "classmethod");
    let positional: Vec<&str> = p.posonlyargs.iter().chain(&p.args).map(|p| p.name().as_str()).collect();
    let index = positional.iter().position(|n| *n == first.0.name().as_str());
    let mut change = Change::default();
    for (file, ranges) in &uses {
        let t = Source::new(db, *file);
        let mut edits: Edits = Vec::new();
        let mut is_called = false;
        for r in ranges {
            let around = nodes(&t, *r);
            if is_import(&t, *r) || matches!(around.first(), Some(AnyNodeRef::StringLiteral(_) | AnyNodeRef::ExprStringLiteral(_))) {
                continue;
            }
            let is_built = builds.contains(&(*file, *r));
            let own_call = around.iter().find_map(|n| n.expr_call()).filter(|c| c.func.range() == *r);
            let Some(call) = call_of(&t, *r).map(|(c, _)| c).or(own_call) else {
                let i = read_at(&around, *r).map_or(0, |(i, _)| i);
                if is_built && !signature::is_handed_on(&t, around[i].range(), around.get(i + 1).copied(), around.get(i + 2).copied()) {
                    continue;
                }
                return Err(format!("{}: it is not called there but handed on", t.place(r.start())));
            };
            let is_bound = is_built || is_class_method || !matches!(&*call.func, Expr::Attribute(a) if certainty::is_class(&t.model, &a.value));
            let given = usize::from(has_receiver && is_bound);
            let items: Vec<_> = call.arguments.iter_source_order().collect();
            let mut taken: Vec<usize> = Vec::new();
            for (i, a) in items.iter().enumerate() {
                let name = match a {
                    ast::ArgOrKeyword::Arg(e) if e.is_starred_expr() => None,
                    ast::ArgOrKeyword::Arg(_) => Some(positional.get(i + given).copied().unwrap_or("")),
                    ast::ArgOrKeyword::Keyword(k) => k.arg.as_ref().map(|n| n.as_str()),
                };
                let Some(name) = name else {
                    return Err(format!("{}: `{}` gives several arguments at once", t.place(a.range().start()), t.str(a.range())));
                };
                if chosen.iter().any(|(p, _)| p.name().as_str() == name) {
                    taken.push(i);
                }
            }
            is_called = true;
            let is_in_place = |n: usize| index == Some(n + given) && items[..n].iter().all(|a| matches!(a, ast::ArgOrKeyword::Arg(_)));
            let (Some(a), Some(z)) = (taken.first(), taken.last()) else {
                let new = format!("{}{title}()", if is_in_place(items.len()) { String::new() } else { format!("{object}=") });
                edits.push(match items.last() {
                    Some(l) => (TextRange::empty(end_of(&t, l, call)), format!(", {new}")),
                    None => (TextRange::empty(call.arguments.start() + TextSize::new(1)), new),
                });
                continue;
            };
            if z - a + 1 != taken.len() {
                return Err(format!("{}: `{}` stands between the arguments that go together", t.place(items[a + 1].range().start()), t.str(items[*a + 1].range())));
            }
            let start = match items[*a] {
                ast::ArgOrKeyword::Arg(e) => outer(&t, e, (&call.arguments).into()).start(),
                ast::ArgOrKeyword::Keyword(k) => k.start(),
            };
            let head = format!("{}{title}(", if is_in_place(*a) { String::new() } else { format!("{object}=") });
            edits.extend(wrapped(&t, TextRange::new(start, end_of(&t, &items[*z], call)), &head));
        }
        if *file == s.file {
            here.extend(edits);
        } else if !edits.is_empty() {
            if is_called {
                let ((from, from_init), (to, to_init)) = (module(db, s), module(db, &t));
                edits.extend(relocate::bring((s, &from, from_init), (&t, &to, to_init), &[title])?);
            }
            change.add(db, *file, relocate::with_order(&t, merged(edits)));
        }
    }
    let (lines, needs) = field_lines(&fields, "    ");
    let start = whole_lines(s, &s.body()[top], top.checked_sub(1).map(|i| &s.body()[i]))?.start();
    let mut edits = field_imports(s, &fields, needs)?;
    edits.push((TextRange::empty(start), format!("@dataclass\nclass {title}:\n{lines}\n\n")));
    edits.extend(here);
    change.add(db, s.file, relocate::with_order(s, merged(edits)));
    Ok((checked(db, s.file, change)?, None))
}

/// Arguments as those of another call. Where each has its own line, they go one step further in.
fn wrapped(s: &Source, at: TextRange, head: &str) -> Edits {
    let line = s.line_start(at.start());
    let indent = s.str(TextRange::new(line, at.start()));
    let has_long_text = s.parsed.tokens(s.db).in_range(at).iter().any(|t| matches!(t.kind(), TokenKind::String | TokenKind::FStringMiddle | TokenKind::TStringMiddle) && s.str(t.range()).contains('\n'));
    let lines: Vec<usize> = s.str(at).match_indices('\n').map(|(i, _)| i + 1).collect();
    if lines.is_empty() || !indent.trim().is_empty() || has_long_text {
        return vec![(TextRange::empty(at.start()), head.to_string()), (TextRange::empty(at.end()), ")".to_string())];
    }
    let mut edits = vec![(TextRange::empty(at.start()), format!("{head}\n{indent}    "))];
    edits.extend(lines.into_iter().map(|i| (TextRange::empty(at.start() + text::size(i)), "    ".to_string())));
    edits.push((TextRange::empty(at.end()), format!(",\n{indent})")));
    edits
}

fn end_of(s: &Source, a: &ast::ArgOrKeyword, call: &ast::ExprCall) -> TextSize {
    match a {
        ast::ArgOrKeyword::Arg(e) => outer(s, e, (&call.arguments).into()).end(),
        ast::ArgOrKeyword::Keyword(k) => outer(s, &k.value, (*k).into()).end(),
    }
}

/// The annotations of a file.
fn annotations(s: &Source) -> Vec<TextRange> {
    struct Finder(Vec<TextRange>);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtFunctionDef(f) => self.0.extend(f.returns.as_ref().map(|r| r.range())),
                AnyNodeRef::Parameter(p) => self.0.extend(p.annotation.as_ref().map(|r| r.range())),
                AnyNodeRef::StmtAnnAssign(a) => self.0.push(a.annotation.range()),
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(vec![]);
    s.body().iter().for_each(|b| f.visit_stmt(b));
    f.0
}

/// The selected part of an annotation, or all of the one at the cursor.
fn annotation_at<'a>(s: &'a Source, range: TextRange) -> Option<&'a Expr> {
    let whole = annotations(s).into_iter().find(|a| a.contains_range(range))?;
    let wanted = if range.is_empty() { whole } else { range };
    expressions(s).into_iter().find(|e| e.range() == wanted)
}

fn expressions<'a>(s: &'a Source) -> Vec<&'a Expr> {
    struct Finder<'a>(Vec<&'a Expr>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn visit_expr(&mut self, e: &'a Expr) {
            self.0.push(e);
            ruff_python_ast::visitor::source_order::walk_expr(self, e);
        }
    }
    let mut f = Finder(vec![]);
    s.body().iter().for_each(|b| f.visit_stmt(b));
    f.0
}

fn to_alias(db: &ProjectDatabase, s: &Source, range: TextRange, name: &str) -> Done {
    let chosen = annotation_at(s, range).ok_or("no type is selected here")?;
    refuse_new(s, name)?;
    let code = s.str(chosen.range());
    if code.contains(['\n', '#']) {
        return Err("the type goes over more than one line".to_string());
    }
    let whole = annotations(s);
    let same: Vec<TextRange> = expressions(s).into_iter().map(Ranged::range).filter(|r| s.str(*r) == code && whole.iter().any(|w| w.contains_range(*r))).collect();
    for r in &same {
        refuse_hidden(s, *r, name)?;
    }
    let top = s.body().iter().position(|b| same.iter().any(|r| b.range().contains_range(*r))).ok_or("the type is not found")?;
    let is_lazy = db.program_file(s.file).program(db).resolver_environment(db).python_version(db) >= PythonVersion::PY312;
    let bound = scopes::bound(s.body());
    let before = scopes::bound(&s.body()[..top]);
    for x in scopes::free_in(chosen, s.text.as_str()) {
        let is_known = bound.iter().any(|(n, _)| *n == x.name);
        if !is_known && !is_python_builtin(&x.name, 14, false) {
            return Err(format!("{}: `{}` does not exist outside of this code", s.place(x.range.start()), x.name));
        }
        let place = before.iter().find(|(n, _)| *n == x.name).map(|(_, r)| *r);
        let is_for_types = place.is_some_and(|r| s.body().iter().any(|b| matches!(b, Stmt::If(i) if s.str(i.test.range()).ends_with("TYPE_CHECKING")) && b.range().contains_range(r)));
        if is_known && !is_lazy && (place.is_none() || is_for_types) {
            return Err(format!("{}: `{}` does not exist yet where the name for the type has to stand", s.place(x.range.start()), x.name));
        }
    }
    let start = whole_lines(s, &s.body()[top], top.checked_sub(1).map(|i| &s.body()[i]))?.start();
    let mut edits = if is_lazy { vec![] } else { imported(s, &[("typing", vec!["TypeAlias"])])? };
    let line = if is_lazy { format!("type {name} = {code}") } else { format!("{name}: TypeAlias = {code}") };
    let is_import = |b: &Stmt| b.is_import_stmt() || b.is_import_from_stmt();
    let is_definition = |b: &Stmt| b.is_function_def_stmt() || b.is_class_def_stmt();
    let gap = if is_definition(&s.body()[top]) { "\n\n\n" } else if top > 0 && is_import(&s.body()[top - 1]) { "\n\n" } else { "\n" };
    edits.push((TextRange::empty(start), format!("{line}{gap}")));
    edits.extend(same.into_iter().map(|r| (r, name.to_string())));
    let mut change = Change::default();
    change.add(db, s.file, relocate::with_order(s, merged(edits)));
    Ok((change, None))
}
