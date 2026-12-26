//! Turns methods into properties and back, and hides an attribute behind a property.

use crate::actions::Offer;
use crate::extract::{indent_of, unit};
use crate::imports::{Edits, ProjectFiles, Source};
use crate::members::{class_at, given, given_with_bases, is_ours};
use crate::moving::Change;
use crate::signature::{Found, Place, chosen, decorators, family, function_at, unknown_receivers};
use crate::turn::{call_of, merged, nodes, uses_of};
use crate::members;
use ruff_db::files::File;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, ExprContext, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use ty_project::ProjectDatabase;
use ty_python_semantic::types::written;

pub const PROPERTY: &str = "method to property";
pub const METHOD: &str = "property to method";
pub const HIDE: &str = "encapsulate";

type Done = Result<(Change, Option<String>), String>;

fn is_special(name: &str) -> bool {
    name.starts_with("__") && name.ends_with("__")
}

/// A method that takes nothing but its object.
fn is_plain(f: &Found) -> bool {
    let p = &f.function.parameters;
    let is_alone = p.posonlyargs.len() + p.args.len() == 1 && p.vararg.is_none() && p.kwarg.is_none() && p.kwonlyargs.is_empty();
    f.class.is_some() && is_alone && !f.function.is_async && !is_special(&f.function.name) && decorators(f.function).all(|(n, _)| matches!(n, "abstractmethod" | "override" | "final"))
}

/// `self.x = …` or `self.x` in a class of the project: the class, and the attribute.
fn attribute_at<'a>(s: &'a Source, range: TextRange) -> Option<(&'a ast::StmtClassDef, &'a ast::ExprAttribute)> {
    let all = nodes(s, range);
    let attribute = all.iter().find_map(|n| match n {
        AnyNodeRef::ExprAttribute(a) if a.attr.range().contains_range(range) => Some(*a),
        _ => None,
    })?;
    matches!(&*attribute.value, Expr::Name(n) if n.id == "self").then_some(())?;
    let class = all.iter().find_map(|n| if let AnyNodeRef::StmtClassDef(c) = n { Some(*c) } else { None })?;
    Some((class, attribute))
}

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    let mut out = Vec::new();
    if !is_ours(db, file) {
        return out;
    }
    let s = Source::new(db, file);
    let mut offer = |what, title: String, new_name: Option<String>| out.push(Offer { what, title, kind: "refactor.rewrite.property", new_name, refused: None });
    if let Some(f) = function_at(s.body(), chosen(&s, range)) {
        let name = f.function.name.as_str();
        if is_plain(&f) && !yields(f.function) {
            offer(PROPERTY, format!("Turn the method `{name}` into a property"), None);
        } else if f.class.is_some() && decorators(f.function).any(|(n, _)| n == "property") {
            offer(METHOD, format!("Turn the property `{name}` into a method"), None);
        }
    }
    if let Some((class, a)) = attribute_at(&s, range)
        && !a.attr.starts_with('_')
        && sets(class, &a.attr).iter().any(|(_, is_set)| *is_set)
        && !is_member(class, &a.attr)
    {
        offer(HIDE, format!("Put the attribute `{}` behind a property", a.attr), Some(format!("_{}", a.attr)));
    }
    out
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, name: &str) -> Done {
    let s = Source::new(db, file);
    if what == HIDE {
        return hide(db, &s, range, name);
    }
    let f = function_at(s.body(), chosen(&s, range)).ok_or("no method is defined here")?;
    turned(db, &s, &f, what == PROPERTY)
}

/// Whether the class body itself has this name.
fn is_member(class: &ast::StmtClassDef, name: &str) -> bool {
    crate::scopes::bound(&class.body).iter().any(|(n, _)| n == name)
}

/// The places where the class names an attribute of `self`, and whether they set it.
fn sets(class: &ast::StmtClassDef, name: &str) -> Vec<(TextRange, bool)> {
    struct Finder<'n>(&'n str, Vec<(TextRange, bool)>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            match node {
                AnyNodeRef::StmtClassDef(_) => return TraversalSignal::Skip,
                AnyNodeRef::ExprAttribute(a) if a.attr.as_str() == self.0 && matches!(&*a.value, Expr::Name(n) if n.id == "self") => {
                    self.1.push((a.attr.range(), matches!(a.ctx, ExprContext::Store)));
                }
                _ => {}
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(name, vec![]);
    class.body.iter().for_each(|b| f.visit_stmt(b));
    f.1
}

fn turned(db: &ProjectDatabase, s: &Source, f: &Found, to_property: bool) -> Done {
    let name = f.function.name.as_str();
    let all = if to_property { family(db, s, f)?.members } else { vec![Place { file: s.file, name: f.function.name.range() }] };
    for m in &all {
        let t = Source::new(db, m.file);
        let Some(class) = function_at(t.body(), m.name).and_then(|g| g.class) else { continue };
        if let Some((_, title)) = written::above_with(&t.model, class, name).filter(|(f, _)| !is_ours(db, *f)) {
            return Err(format!("`{title}.{name}`, which it overrides, is not part of the project"));
        }
        if written::is_protocol(&t.model, class) {
            return Err(format!("`{}` is a protocol: classes that fit it don't have to name it, so they can't be found for sure", class.name));
        }
    }
    let mut change = Change::default();
    let mut known: FxHashSet<(File, TextRange)> = FxHashSet::default();
    let mut by_file: Vec<(File, Edits)> = Vec::new();
    let mut add = |file: File, edit: (TextRange, String)| match by_file.iter_mut().find(|(f, _)| *f == file) {
        Some((_, all)) if all.contains(&edit) => {}
        Some((_, all)) => all.push(edit),
        None => by_file.push((file, vec![edit])),
    };
    if !to_property {
        let class = f.class.ok_or("this is not in a class")?;
        let own = Place { file: s.file, name: class.name.range() };
        let same = |t: &Source, c: &ast::StmtClassDef| -> Option<String> {
            let all: Vec<TextRange> = crate::scopes::bound(&c.body).into_iter().filter(|(n, _)| n == name).map(|(_, r)| r).collect();
            all.first().map(|r| t.place(r.start()))
        };
        if class.body.iter().filter(|b| matches!(b, Stmt::FunctionDef(g) if g.name.as_str() == name)).count() > 1 {
            return Err(format!("`{name}` can be set too, or is defined twice"));
        }
        for (title, p) in members::above(db, &own).into_iter().chain(members::below(db, &own)) {
            let t = Source::new(db, p.file);
            if let Some(place) = class_at(&t, p.name).and_then(|c| same(&t, c)) {
                return Err(format!("{place}: `{title}` has a `{name}` as well, which has to stay the same kind"));
            }
        }
    }
    for m in &all {
        let t = Source::new(db, m.file);
        let g = function_at(t.body(), m.name).ok_or("a method is not found")?;
        if to_property {
            if !is_plain(&g) {
                return Err(format!("{}: `{name}` takes more than its object there, or has a decorator", t.place(m.name.start())));
            }
            if yields(g.function) {
                return Err(format!("{}: `{name}` is a generator", t.place(m.name.start())));
            }
            let at = g.function.start();
            let indent = indent_of(&t, at).ok_or("the method stands behind other code")?;
            add(m.file, (TextRange::empty(at), format!("@property\n{indent}")));
        } else {
            let (_, at) = decorators(g.function).find(|(n, _)| *n == "property").ok_or("this is not a property")?;
            add(m.file, (TextRange::new(t.line_start(at.start()), t.line_end(at.end())), String::new()));
        }
        let (uses, names) = uses_of(db, m);
        known.extend(names);
        for (file, ranges) in uses {
            let u = Source::new(db, file);
            for r in ranges {
                if all.iter().any(|m| m.file == file && m.name == r) {
                    continue;
                }
                if to_property {
                    let Some((call, _)) = call_of(&u, r) else {
                        return Err(format!("{}: `{name}` is not called there but handed on", u.place(r.start())));
                    };
                    let Expr::Attribute(read) = &*call.func else { return Err(format!("{}: `{name}` is reached in another way", u.place(r.start()))) };
                    if !call.arguments.is_empty() || ty_python_semantic::types::certainty::is_class(&u.model, &read.value) {
                        return Err(format!("{}: it is called with something else there", u.place(r.start())));
                    }
                    let gap = TextRange::new(call.func.end(), call.end());
                    if u.str(gap).contains('#') {
                        return Err(format!("{}: a comment would be lost", u.place(r.start())));
                    }
                    if nodes(&u, call.range()).get(1).is_some_and(|n| matches!(n, AnyNodeRef::StmtExpr(_))) {
                        return Err(format!("{}: it is called for what it does there, not for what it gives", u.place(r.start())));
                    }
                    add(file, (gap, String::new()));
                } else {
                    let read = nodes(&u, r).into_iter().find_map(|n| if let AnyNodeRef::ExprAttribute(a) = n { Some(a) } else { None });
                    let read = read.filter(|a| a.attr.range() == r).ok_or_else(|| format!("{}: `{name}` is named in another way", u.place(r.start())))?;
                    if !read.ctx.is_load() || ty_python_semantic::types::certainty::is_class(&u.model, &read.value) {
                        return Err(format!("{}: it is not read from an object there", u.place(r.start())));
                    }
                    add(file, (TextRange::empty(read.end()), "()".to_string()));
                }
            }
        }
    }
    if let Some(place) = unknown_receivers(db, name, &known).first() {
        return Err(format!("{place}: this may be the same, but the type before `.{name}` is unknown"));
    }
    for (file, edits) in by_file {
        change.add(db, file, merged(edits));
    }
    Ok((change, as_text(db, name, to_property)))
}

/// Text that is the name and may be read as one: `LocalProxy(context, "request")`.
fn as_text(db: &ProjectDatabase, name: &str, to_property: bool) -> Option<String> {
    let mut all = Vec::new();
    for file in db.project_files() {
        let t = Source::new(db, file);
        for quote in ['"', '\''] {
            let wanted = format!("{quote}{name}{quote}");
            all.extend(t.text.as_str().match_indices(&wanted).map(|(i, w)| {
                let at = TextRange::at(crate::text::size(i), crate::text::size(w.len()));
                // `getattr(context, "request")` and the like come first.
                let is_asked = nodes(&t, at).iter().find_map(|n| if let AnyNodeRef::Arguments(a) = n { Some(a.args.iter().skip(1).any(|e| e.range() == at)) } else { None });
                (t.place(at.start()), is_asked == Some(true))
            }));
        }
    }
    let first = &all.iter().find(|(_, is_asked)| *is_asked).or(all.first())?.0;
    let more = if all.len() > 1 { format!(" and {} more places", all.len() - 1) } else { String::new() };
    let now = if to_property { "a value and no method" } else { "a method and no value" };
    Some(format!("`{name}` stands as text at {first}{more}: where that is read from an object, it gives {now} from now on"))
}

fn yields(f: &ast::StmtFunctionDef) -> bool {
    let code = crate::extract::Selected::Statements(&f.body);
    crate::extract::does(&code).yields.is_some()
}

fn hide(db: &ProjectDatabase, s: &Source, range: TextRange, new: &str) -> Done {
    let (class, a) = attribute_at(s, range).ok_or("no attribute of `self` is here")?;
    let old = a.attr.as_str();
    let new = if new.is_empty() { format!("_{old}") } else { new.to_string() };
    if !ruff_python_stdlib::identifiers::is_identifier(&new) || new == old {
        return Err(format!("`{new}` can't be the new name"));
    }
    let own = Place { file: s.file, name: class.name.range() };
    if given_with_bases(db, &own).contains(&new) {
        return Err(format!("`{}` has a `{new}` already", class.name));
    }
    if is_member(class, old) || is_member(class, "__slots__") {
        return Err(format!("the class body names `{old}` or `__slots__`"));
    }
    if !class.decorator_list.is_empty() {
        return Err(format!("{}: the decorator may read the attributes", s.place(class.decorator_list[0].start())));
    }
    for (title, p) in members::above(db, &own).into_iter().chain(members::below(db, &own)) {
        let t = Source::new(db, p.file);
        if let Some(c) = class_at(&t, p.name)
            && given(c).contains(old)
        {
            return Err(format!("{}: `{title}` sets `{old}` as well", t.place(p.name.start())));
        }
    }
    let mut edits: Edits = sets(class, old).into_iter().map(|(r, _)| (r, new.clone())).collect();
    // The type that is written where it is set, or that of a parameter which is stored as it is.
    let ty = class.body.iter().filter_map(|b| b.as_function_def_stmt()).find_map(|f| {
        f.body.iter().find_map(|b| match b {
            Stmt::AnnAssign(x) if matches!(&*x.target, Expr::Attribute(t) if t.attr.as_str() == old) => Some(s.str(x.annotation.range()).to_string()),
            Stmt::Assign(x) if x.targets.iter().any(|t| matches!(t, Expr::Attribute(t) if t.attr.as_str() == old)) => {
                let Expr::Name(n) = &*x.value else { return None };
                let p = f.parameters.iter().find(|p| p.name().as_str() == n.id.as_str())?;
                (!p.is_variadic()).then(|| p.annotation()).flatten().map(|a| s.str(a.range()).to_string())
            }
            _ => None,
        })
    });
    let step = unit(s);
    let first = class.body.iter().find_map(|b| b.as_function_def_stmt().filter(|f| f.name.as_str() == "__init__")).map(|f| f.range());
    let after = first.or_else(|| class.body.last().map(Ranged::range)).ok_or("the class has no body")?;
    let start = class.body.iter().find(|b| b.range() == after).map_or(after.start(), Ranged::start);
    let indent = indent_of(s, start).ok_or("the class stands in one line")?;
    let (result, value) = match &ty {
        Some(t) => (format!(" -> {t}"), format!("value: {t}")),
        None => (String::new(), "value".to_string()),
    };
    let nothing = if ty.is_some() { " -> None" } else { "" };
    let code = format!(
        "{indent}@property\n{indent}def {old}(self){result}:\n{indent}{step}return self.{new}\n\n{indent}@{old}.setter\n{indent}def {old}(self, {value}){nothing}:\n{indent}{step}self.{new} = value\n"
    );
    let end = s.line_end(after.end());
    let has_break = s.str(TextRange::new(after.end(), end)).ends_with('\n');
    edits.push((TextRange::empty(end), format!("{}\n{code}", if has_break { "" } else { "\n" })));
    let mut change = Change::default();
    change.add(db, s.file, edits);
    Ok((change, None))
}
