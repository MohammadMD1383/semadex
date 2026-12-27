//! Creates what the code uses and nobody has written yet: a function, class, variable or member,
//! with the parameters that the call gives.

use crate::actions::Offer;
use crate::annotation::{self, Spot, Writer};
use crate::extract::{around, indent_of, unit, variables};
use crate::imports::{Edits, ProjectFiles, in_each, Source, absolute, is_docstring, package_of};
use crate::members::{self, class_at, given_with_bases, is_ours, module, put_in};
use crate::moving::Change;
use crate::names::Names;
use crate::signature::{self, Place, function_at};
use crate::turn::nodes;
use crate::{relocate, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_project::ProjectDatabase;
use ty_python_semantic::types::{certainty, written};

pub const FUNCTION: &str = "create function";
pub const CLASS: &str = "create class";
pub const VARIABLE: &str = "create variable";
pub const CONSTANT: &str = "create constant";
pub const PARAMETER: &str = "create parameter";
pub const METHOD: &str = "create method";
pub const ATTRIBUTE: &str = "create attribute";
pub const PROPERTY: &str = "create property";
pub const ARGUMENT: &str = "add parameter";

pub const ALL: &[&str] = &[FUNCTION, CLASS, VARIABLE, CONSTANT, PARAMETER, METHOD, ATTRIBUTE, PROPERTY, ARGUMENT];

type Done = Result<(Change, Option<String>), String>;

/// What is missing, and where it would be.
enum Missing<'a> {
    /// A name of this file.
    Name(&'a ast::ExprName),
    /// A name of another module: by an import, or read from the module.
    Of(File, String),
    /// A member of a class.
    Member { class: Place, name: String, is_class: bool },
    /// A keyword that the function doesn't take, and its value.
    Keyword { function: Place, name: String, value: &'a Expr },
}

/// How the missing thing is used.
struct Use<'a> {
    call: Option<&'a ast::ExprCall>,
    is_async: bool,
    /// The type of the result, as far as the place of the call tells.
    result: Option<String>,
    /// It stands where only a class can stand, and whether as an exception.
    is_class: bool,
    is_exception: bool,
    is_decorator: bool,
    is_argument: bool,
    /// One with a name that says that it gets called, as in `key=order`.
    is_keyword: bool,
    /// The function around it has types.
    is_typed: bool,
}

fn missing<'a>(db: &ProjectDatabase, s: &'a Source, range: TextRange) -> Option<Missing<'a>> {
    let all = nodes(s, range);
    let is_here = |r: TextRange| r.contains_range(range) || !range.is_empty() && range.contains_range(r);
    match all.first()? {
        AnyNodeRef::ExprName(n) if n.ctx.is_load() => {
            let name = n.id.as_str();
            let is_built_in = is_python_builtin(name, 14, false) || matches!(name, "__file__" | "__name__" | "__doc__" | "__package__" | "__spec__" | "__path__" | "__loader__" | "__builtins__" | "__class__" | "__debug__");
            let a = around(s, n.range())?;
            let is_bound = scopes::bound(s.body()).iter().any(|(b, _)| b == name)
                || variables(&a.functions).contains(name)
                || a.inner.contains(name)
                || all.iter().any(|x| matches!(x, AnyNodeRef::StmtClassDef(c) if a.is_in_class_body && scopes::bound(&c.body).iter().any(|(b, _)| b == name) || c.type_params.as_ref().is_some_and(|t| t.iter().any(|t| t.name().as_str() == name))))
                || a.functions.iter().any(|f| f.type_params.as_ref().is_some_and(|t| t.iter().any(|t| t.name().as_str() == name)));
            if !is_built_in && certainty::is_unknown(&s.model, &Expr::Name((*n).clone())) {
                // Imported from a module that hasn't got it.
                let from = imports_from(s).into_iter().find_map(|(i, a)| (a.asname.as_ref().unwrap_or(&a.name).as_str() == name).then_some((i, a)));
                if let Some((i, a)) = from {
                    return missing_from(db, s, i, a);
                }
            }
            let has_star = || s.text.as_str().contains("import *");
            (!is_built_in && !is_bound && certainty::is_unknown(&s.model, &Expr::Name((*n).clone())) || !is_built_in && !is_bound && !has_star()).then_some(Missing::Name(n))
        }
        AnyNodeRef::Alias(_) | AnyNodeRef::Identifier(_) | AnyNodeRef::ExprAttribute(_) | AnyNodeRef::Keyword(_) => all.iter().find_map(|n| match n {
            AnyNodeRef::Alias(a) if a.name.as_str() != "*" => {
                let from = all.iter().find_map(|n| if let AnyNodeRef::StmtImportFrom(i) = n { Some(*i) } else { None })?;
                missing_from(db, s, from, a)
            }
            AnyNodeRef::ExprAttribute(a) if is_here(a.attr.range()) && a.ctx.is_load() => {
                let name = a.attr.to_string();
                if let Some(m) = certainty::module(&s.model, &a.value) {
                    return missing_in(db, &Names::new(db), m.name(db).as_str(), &name);
                }
                let (file, at, is_class) = certainty::owner(&s.model, &a.value)?;
                let class = Place { file, name: at };
                let is_new = is_ours(db, file) && !given_with_bases(db, &class).contains(&name) && certainty::is_unknown(&s.model, &Expr::Attribute((*a).clone()));
                is_new.then_some(Missing::Member { class, name, is_class })
            }
            AnyNodeRef::Keyword(k) if k.arg.as_ref().is_some_and(|n| is_here(n.range())) => {
                let call = all.iter().find_map(|n| if let AnyNodeRef::ExprCall(c) = n { Some(*c) } else { None })?;
                let name = k.arg.as_ref()?.to_string();
                let (file, at, _) = certainty::definition(&s.model, &call.func)?;
                if !is_ours(db, file) {
                    return None;
                }
                let t = Source::new(db, file);
                let at = match class_at(&t, at) {
                    Some(c) if is_dataclass(c) => {
                        let has = given_with_bases(db, &Place { file, name: at }).contains(&name);
                        return (!has).then_some(Missing::Member { class: Place { file, name: at }, name, is_class: true });
                    }
                    Some(c) => c.body.iter().find_map(|b| b.as_function_def_stmt().filter(|f| f.name.as_str() == "__init__"))?.name.range(),
                    None => at,
                };
                let f = function_at(t.body(), at)?.function;
                let takes = f.parameters.kwarg.is_some() || f.parameters.iter().any(|p| p.name().as_str() == name);
                (!takes).then_some(Missing::Keyword { function: Place { file, name: at }, name, value: &k.value })
            }
            _ => None,
        }),
        _ => None,
    }
}

fn missing_from<'a>(db: &ProjectDatabase, s: &Source, from: &ast::StmtImportFrom, a: &ast::Alias) -> Option<Missing<'a>> {
    let (own, is_init) = module(db, s);
    let wanted = absolute(from.level, from.module.as_ref().map(|m| m.as_str()), package_of(&own, is_init))?;
    missing_in(db, &Names::new(db), &wanted, a.name.as_str())
}

/// All `from … import …` of a file, inside functions too.
fn imports_from<'a>(s: &'a Source) -> Vec<(&'a ast::StmtImportFrom, &'a ast::Alias)> {
    struct Finder<'a>(Vec<(&'a ast::StmtImportFrom, &'a ast::Alias)>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn visit_stmt(&mut self, b: &'a Stmt) {
            match b {
                Stmt::ImportFrom(i) => self.0.extend(i.names.iter().map(|a| (i, a))),
                b => ruff_python_ast::visitor::source_order::walk_stmt(self, b),
            }
        }
        fn visit_expr(&mut self, _: &'a Expr) {}
    }
    let mut f = Finder(vec![]);
    s.body().iter().for_each(|b| f.visit_stmt(b));
    f.0
}

fn missing_in<'a>(db: &ProjectDatabase, names: &Names, module: &str, name: &str) -> Option<Missing<'a>> {
    let file = names.file(db, module)?;
    let is_there = names.module(db, module)?.has(name) || names.is_module(db, &format!("{module}.{name}"));
    (is_ours(db, file) && !is_there && Source::new(db, file).body().iter().all(|b| !matches!(b, Stmt::ImportFrom(i) if i.names.iter().any(|a| a.name.as_str() == "*")))).then(|| Missing::Of(file, name.to_string()))
}

pub fn is_dataclass(c: &ast::StmtClassDef) -> bool {
    c.decorator_list.iter().any(|d| {
        let e = if let Expr::Call(c) = &d.expression { &c.func } else { &d.expression };
        matches!(e, Expr::Name(n) if n.id == "dataclass") || matches!(e, Expr::Attribute(a) if a.attr.as_str() == "dataclass")
    }) && !c.body.iter().any(|b| matches!(b, Stmt::FunctionDef(f) if f.name.as_str() == "__init__"))
}

/// The name of a class in capitals, such as `Cart`, not `MAX`.
fn is_class_name(name: &str) -> bool {
    let bare = name.trim_start_matches('_');
    bare.starts_with(char::is_uppercase) && (bare.len() == 1 || bare.contains(char::is_lowercase))
}

fn is_constant_name(name: &str) -> bool {
    name.contains(char::is_uppercase) && !name.contains(char::is_lowercase)
}

fn callee(e: &Expr) -> Option<&str> {
    match e {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => Some(a.attr.as_str()),
        _ => None,
    }
}

/// `NotFoundError`, by its name.
fn is_error_name(name: &str) -> bool {
    is_class_name(name) && ["Error", "Exception", "Warning"].iter().any(|e| name.ends_with(e))
}

/// How the expression at this place is used.
fn use_at<'a>(s: &'a Source, at: TextRange) -> Use<'a> {
    let mut all = nodes(s, at).into_iter().skip_while(|n| !n.is_expression() || !n.range().contains_range(at)).peekable();
    // With what stands before the name.
    let mut this = at;
    while let Some(n) = all.peek() {
        if n.range() == at || matches!(n, AnyNodeRef::ExprAttribute(a) if a.attr.range() == at) {
            this = n.range();
            all.next();
        } else {
            break;
        }
    }
    let mut out = Use { call: None, is_async: false, result: None, is_class: false, is_exception: false, is_decorator: false, is_argument: false, is_keyword: false, is_typed: false };
    let mut up: Vec<AnyNodeRef<'a>> = all.collect();
    if let Some(AnyNodeRef::ExprCall(c)) = up.first().copied()
        && c.func.range() == this
    {
        out.call = Some(c);
        this = c.range();
        up.remove(0);
        if let Some(AnyNodeRef::ExprAwait(a)) = up.first().copied() {
            out.is_async = true;
            this = a.range();
            up.remove(0);
        }
    }
    let is_quoted = |r: TextRange| r.contains_range(this);
    for (i, n) in up.iter().enumerate() {
        match n {
            AnyNodeRef::Decorator(_) if i == 0 => out.is_decorator = true,
            AnyNodeRef::Arguments(_) => {
                match up.get(i + 1) {
                    Some(AnyNodeRef::StmtClassDef(_)) if out.call.is_none() => out.is_class = true,
                    Some(AnyNodeRef::ExprCall(c)) => {
                        let is_check = matches!(&*c.func, Expr::Name(n) if matches!(n.id.as_str(), "isinstance" | "issubclass")) && c.arguments.args.get(1).is_some_and(|a| a.range().contains_range(this));
                        out.is_class |= is_check;
                        if i == 0 && matches!(callee(&c.func), Some("raises" | "assertRaises" | "assertRaisesRegex" | "warns")) {
                            (out.is_class, out.is_exception) = (true, true);
                        }
                        out.is_argument |= i == 0;
                    }
                    _ => {}
                }
                break;
            }
            AnyNodeRef::Keyword(k) if i == 0 => {
                let name = k.arg.as_ref().map_or("", |a| a.as_str());
                out.is_keyword = matches!(name, "key" | "target" | "default_factory" | "hook") || ["callback", "handler", "func", "function", "factory", "_fn", "_hook"].iter().any(|w| name.ends_with(w)) || name.starts_with("on_");
                out.is_argument = out.is_keyword;
            }
            AnyNodeRef::Keyword(_) => {}
            AnyNodeRef::StmtRaise(_) => (out.is_class, out.is_exception) = (true, true),
            AnyNodeRef::ExceptHandlerExceptHandler(h) => {
                let is_it = h.type_.as_ref().is_some_and(|t| t.range().contains_range(this));
                (out.is_class, out.is_exception) = (is_it, is_it);
                break;
            }
            AnyNodeRef::StmtFunctionDef(f) => {
                out.is_class |= f.returns.as_ref().is_some_and(|r| is_quoted(r.range())) || f.parameters.iter().any(|p| p.annotation().is_some_and(|a| is_quoted(a.range())));
                break;
            }
            AnyNodeRef::StmtAnnAssign(a) => {
                out.is_class |= is_quoted(a.annotation.range());
                break;
            }
            AnyNodeRef::StmtClassDef(_) => break,
            _ => {}
        }
    }
    let is_test = |e: &Expr| e.range() == this;
    out.is_typed = up.iter().find_map(|n| if let AnyNodeRef::StmtFunctionDef(f) = n { Some(signature::has_types(f)) } else { None }) == Some(true);
    out.result = match up.first() {
        Some(AnyNodeRef::StmtExpr(_)) => Some("None".to_string()),
        Some(AnyNodeRef::StmtIf(i)) if is_test(&i.test) => Some("bool".to_string()),
        Some(AnyNodeRef::ElifElseClause(i)) if i.test.as_ref().is_some_and(is_test) => Some("bool".to_string()),
        Some(AnyNodeRef::StmtWhile(i)) if is_test(&i.test) => Some("bool".to_string()),
        Some(AnyNodeRef::ExprIf(i)) if is_test(&i.test) => Some("bool".to_string()),
        Some(AnyNodeRef::StmtAssert(i)) if is_test(&i.test) => Some("bool".to_string()),
        Some(AnyNodeRef::ExprUnaryOp(u)) if u.op == ast::UnaryOp::Not => Some("bool".to_string()),
        Some(AnyNodeRef::ExprFString(_) | AnyNodeRef::InterpolatedElement(_)) => Some("str".to_string()),
        Some(AnyNodeRef::StmtAnnAssign(a)) => Some(s.str(a.annotation.range()).to_string()),
        Some(AnyNodeRef::StmtReturn(_)) => {
            let f = up.iter().find_map(|n| if let AnyNodeRef::StmtFunctionDef(f) = n { Some(*f) } else { None });
            f.and_then(|f| f.returns.as_ref()).map(|r| s.str(r.range()).to_string())
        }
        _ => None,
    };
    out
}

/// The first use of an imported name that says how it is meant, or else its import.
fn use_of_import<'a>(s: &'a Source, name: &str) -> Use<'a> {
    struct Finder<'n>(&'n str, Vec<TextRange>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprName(n) = node
                && n.id == self.0
            {
                self.1.push(n.range());
            }
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(name, vec![]);
    s.body().iter().for_each(|b| f.visit_stmt(b));
    let mut uses: Vec<Use> = f.1.into_iter().map(|at| use_at(s, at)).collect();
    let best = uses.iter().position(|u| u.is_class).or_else(|| uses.iter().position(|u| u.call.is_some())).unwrap_or(0);
    if uses.is_empty() { Use { call: None, is_async: false, result: None, is_class: false, is_exception: false, is_decorator: false, is_argument: false, is_keyword: false, is_typed: false } } else { uses.swap_remove(best) }
}

/// The name that an import gives the thing.
fn bound_name(s: &Source, range: TextRange, name: &str) -> String {
    let of = |n: &AnyNodeRef| match n {
        AnyNodeRef::Alias(a) => a.asname.as_ref().map(|n| n.to_string()),
        AnyNodeRef::ExprName(n) => Some(n.id.to_string()),
        _ => None,
    };
    nodes(s, range).iter().find_map(of).unwrap_or_else(|| name.to_string())
}

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    let mut out = Vec::new();
    if !is_ours(db, file) {
        return out;
    }
    let s = Source::new(db, file);
    let Some(found) = missing(db, &s, range) else { return out };
    let mut offer = |what, title: String, new_name: Option<&str>| out.push(Offer { what, title, kind: "quickfix", new_name: new_name.map(str::to_string), refused: None });
    // `x.` without a name.
    if matches!(&found, Missing::Member { name, .. } if name.is_empty()) || crate::meant::is_in_broken_line(&s, range) {
        return out;
    }
    let shown = |file: File| text::disk_path(db, file).and_then(|p| p.file_name()).unwrap_or("").to_string();
    match &found {
        Missing::Name(n) => {
            // `typing.Any` without the import.
            let is_module = nodes(&s, n.range()).iter().any(|p| matches!(p, AnyNodeRef::ExprAttribute(a) if a.value.range() == n.range())) && s.model.resolve_module(Some(n.id.as_str()), 0).is_some();
            if is_module || crate::meant::is_in_broken_line(&s, n.range()) || crate::meant::early(db, file, n.range()).is_some() {
                return out;
            }
            let u = use_at(&s, n.range());
            let name = n.id.as_str();
            let is_called = u.call.is_some() || u.is_decorator;
            if u.is_class || is_called && is_class_name(name) {
                offer(CLASS, format!("Create the class `{name}`"), None);
                return out;
            }
            if !is_called && is_class_name(name) {
                offer(CLASS, format!("Create the class `{name}`"), None);
            }
            let is_callback = u.is_argument && !is_constant_name(name) && !is_class_name(name);
            if is_callback && u.is_keyword {
                offer(FUNCTION, format!("Create the function `{name}`"), None);
            }
            if !is_called {
                let a = around(&s, n.range());
                let is_inside = a.as_ref().is_some_and(|a| !a.functions.is_empty());
                if is_constant_name(name) || !is_inside {
                    offer(CONSTANT, format!("Create the constant `{name}` of the module, with this value"), Some("None"));
                } else {
                    offer(VARIABLE, format!("Create the variable `{name}`, with this value"), Some("None"));
                }
                let can_take = || nodes(&s, n.range()).iter().find_map(|x| x.as_stmt_function_def()).is_some_and(|f| crate::signature::offer(db, file, f.name.range()).is_some());
                if is_inside && !is_constant_name(name) && a.is_some_and(|a| !a.in_lambda) && can_take() {
                    offer(PARAMETER, format!("Make `{name}` a parameter of the function: `{name}: type = value`, where the value is what calls give"), Some(&format!("{name}=None")));
                }
            }
            if is_called || is_callback && !u.is_keyword {
                offer(FUNCTION, format!("Create the function `{name}`"), None);
            }
        }
        Missing::Of(file, name) => {
            let local = bound_name(&s, range, name);
            let is_import = nodes(&s, range).iter().any(|n| matches!(n, AnyNodeRef::Alias(_)));
            let u = if is_import { use_of_import(&s, &local) } else { use_at(&s, attribute_name(&s, range)) };
            let to = shown(*file);
            if u.is_class || is_class_name(name) {
                offer(CLASS, format!("Create the class `{name}` in {to}"), None);
            } else if is_constant_name(name) {
                offer(CONSTANT, format!("Create the constant `{name}` in {to}, with this value"), Some("None"));
            } else {
                offer(FUNCTION, format!("Create the function `{name}` in {to}"), None);
                if u.call.is_none() {
                    offer(CONSTANT, format!("Create the variable `{name}` in {to}, with this value"), Some("None"));
                }
            }
        }
        Missing::Member { class, name, is_class } => {
            let t = Source::new(db, class.file);
            let title = t.str(class.name);
            let kind = class_at(&t, class.name).map(|c| kind_of(db, &t, c));
            let is_keyword = nodes(&s, range).iter().any(|n| matches!(n, AnyNodeRef::Keyword(k) if k.arg.as_ref().is_some_and(|n| n.range().contains_range(range))));
            let u = use_at(&s, attribute_name(&s, range));
            match kind {
                Some(Kind::Fields) if is_keyword || !is_class && u.call.is_none() => {
                    offer(ATTRIBUTE, format!("Create the field `{name}` in `{title}`: `type = value`"), Some(&field_type(db, &s, &t, range)));
                }
                Some(Kind::Enum) if *is_class && u.call.is_none() => {
                    offer(ATTRIBUTE, format!("Create the member `{name}` in `{title}`, with this value"), Some(&next_value(&t, class, name)));
                }
                _ if u.call.is_some() || u.is_argument => {
                    offer(METHOD, format!("Create the method `{name}` in `{title}`"), None);
                    if u.call.is_none() {
                        offer(ATTRIBUTE, format!("Create the attribute `{name}` in `{title}`, with this value"), Some("None"));
                    }
                }
                _ => {
                    offer(ATTRIBUTE, format!("Create the attribute `{name}` in `{title}`, with this value"), Some("None"));
                    if !is_class {
                        offer(PROPERTY, format!("Create the property `{name}` in `{title}`"), None);
                    }
                }
            }
        }
        Missing::Keyword { function, name, value } => {
            let t = Source::new(db, function.file);
            let f = t.str(function.name);
            let of = function_at(t.body(), function.name).and_then(|f| f.class).filter(|_| f == "__init__").map_or(f, |c| c.name.as_str());
            let is_typed = function_at(t.body(), function.name).is_some_and(|f| signature::has_types(f.function));
            let names = Names::new(db);
            let mut w = Writer::new(&t, &names);
            let ty = written::of_expression(&s.model, value).filter(|_| is_typed && value_known(value)).and_then(|p| w.text(&p, Spot { at: function.name.start(), is_read: true })).filter(|_| w.imports().is_empty());
            let wish = match ty {
                Some(ty) if ty != "None" => format!("{name}: {ty} | None = None").replace("None | None", "None"),
                _ => format!("{name}=None"),
            };
            offer(ARGUMENT, format!("Add the parameter `{name}` to `{of}`: `name: type = value`"), Some(&wish));
        }
    }
    out
}

/// The type of a new field, after the value that a call gives it.
fn field_type(db: &ProjectDatabase, s: &Source, t: &Source, range: TextRange) -> String {
    let value = nodes(s, range).iter().find_map(|n| if let AnyNodeRef::Keyword(k) = n { Some(&k.value) } else { None });
    let names = Names::new(db);
    let mut w = Writer::new(t, &names);
    let ty = value.filter(|v| value_known(v)).and_then(|v| written::of_expression(&s.model, v)).filter(|p| s.file == t.file || !p.iter().any(|p| p.contains("\u{1}\u{2}")));
    let ty = ty.and_then(|p| w.text(&p, Spot { at: TextSize::new(0), is_read: true })).filter(|_| w.imports().is_empty());
    match ty {
        Some(ty) => format!("{ty} | None = None"),
        None => "object = None".to_string(),
    }
}

fn value_known(e: &Expr) -> bool {
    !e.is_none_literal_expr()
}

/// The name of the attribute at a place, whose selection can be a part of it.
fn attribute_name(s: &Source, range: TextRange) -> TextRange {
    nodes(s, range).iter().find_map(|n| match n {
        AnyNodeRef::ExprAttribute(a) if a.attr.range().contains_range(range) || range.contains_range(a.attr.range()) => Some(a.attr.range()),
        AnyNodeRef::ExprName(n) if n.range().contains_range(range) => Some(n.range()),
        _ => None,
    }).unwrap_or(range)
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Plain,
    /// A dataclass or something like it.
    Fields,
    Enum,
}

fn kind_of(db: &ProjectDatabase, t: &Source, c: &ast::StmtClassDef) -> Kind {
    let above = members::above(db, &Place { file: t.file, name: c.name.range() });
    if above.iter().any(|(n, _)| matches!(n.as_str(), "Enum" | "IntEnum" | "StrEnum" | "Flag" | "IntFlag" | "ReprEnum")) {
        return Kind::Enum;
    }
    let is_of_fields = |n: &str| matches!(n, "NamedTuple" | "BaseModel" | "TypedDict" | "Struct");
    let is_named = c.bases().iter().any(|b| matches!(b, Expr::Name(n) if is_of_fields(&n.id)) || matches!(b, Expr::Attribute(a) if is_of_fields(&a.attr)));
    if is_dataclass(c) || is_named || above.iter().any(|(n, _)| is_of_fields(n)) { Kind::Fields } else { Kind::Plain }
}

/// A value for a new member of an enum, like those that are there.
fn next_value(t: &Source, class: &Place, name: &str) -> String {
    let Some(c) = class_at(t, class.name) else { return "None".to_string() };
    let values: Vec<&Expr> = c.body.iter().filter_map(|b| if let Stmt::Assign(a) = b { Some(&*a.value) } else { None }).collect();
    match values.last() {
        Some(Expr::StringLiteral(l)) => {
            let last = l.value.to_str();
            let new = if last.contains(char::is_lowercase) { name.to_lowercase() } else { name.to_string() };
            let quote = t.str(l.range()).chars().next().filter(|c| *c == '\'').unwrap_or('"');
            format!("{quote}{}{quote}", if last.contains('-') { new.replace('_', "-") } else { new })
        }
        Some(Expr::NumberLiteral(_)) => {
            let all: Vec<i64> = values.iter().filter_map(|v| t.str(v.range()).parse().ok()).collect();
            let is_flag = all.len() > 2 && all.iter().all(|n| n.count_ones() <= 1);
            let last = all.iter().max().copied().unwrap_or(0);
            (if is_flag { last * 2 } else { last + 1 }).to_string()
        }
        Some(e) => t.str(e.range()).to_string(),
        None => "1".to_string(),
    }
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str, given: &str) -> Done {
    let s = Source::new(db, file);
    let found = missing(db, &s, range).ok_or("nothing is missing here")?;
    let names = Names::new(db);
    let mut change = Change::default();
    let note = |place: String, name: &str| Some(format!("`{name}` is a draft, in {place}"));
    match &found {
        Missing::Name(n) => {
            let name = n.id.as_str();
            if what == PARAMETER {
                return parameter(db, &s, n, given);
            }
            if what == VARIABLE {
                expression(given)?;
                let a = around(&s, n.range()).ok_or("no statement is here")?;
                let at = a.statement.start();
                let indent = indent_of(&s, at).ok_or("another statement stands before it in this line")?;
                change.add(db, file, vec![(TextRange::empty(at), format!("{name} = {given}\n{indent}"))]);
                return Ok((change, None));
            }
            let u = use_at(&s, n.range());
            let here = s.body().iter().position(|b| b.range().contains_range(n.range())).ok_or("no statement is here")?;
            let early = early_use(db, &s, name);
            let is_late = early.is_none();
            let top = early.map_or(here, |e| e.min(here));
            // What runs while the module loads needs it before.
            let is_below = is_late && !matches!(what, CONSTANT);
            let at = if is_below { s.body()[top].end() } else { s.body()[top].start() };
            let mut w = Writer::new(&s, &names);
            let others = sources(db, other_calls(db, &s, &found, u.call));
            let calls: Vec<Call> = u.call.map(|c| (&s, c)).into_iter().chain(others.iter().filter_map(|(t, at)| Some((t, call_at(t, *at)?)))).collect();
            let code = made(&s, &s, &mut w, what, name, &u, &calls, given, at)?;
            let mut edits = w.imports();
            if what == CONSTANT {
                edits.push(constant(&s, &code, at));
            } else if is_below {
                edits.push((TextRange::empty(s.line_end(at)), format!("{}\n\n{code}", if s.str(TextRange::new(at, s.line_end(at))).ends_with('\n') { "" } else { "\n" })));
            } else {
                let before = top.checked_sub(1).map(|i| &s.body()[i]);
                let lines = relocate::lines_of(&s, &s.body()[top], before)?;
                edits.push((TextRange::empty(lines.start()), format!("{code}\n\n")));
            }
            change.add(db, file, relocate::with_order(&s, edits));
            Ok((change, if what == FUNCTION { note("this file".to_string(), name) } else { None }))
        }
        Missing::Of(to, name) => {
            let t = Source::new(db, *to);
            let is_import = nodes(&s, range).iter().any(|n| matches!(n, AnyNodeRef::Alias(_)));
            let u = if is_import { use_of_import(&s, &bound_name(&s, range, name)) } else { use_at(&s, attribute_name(&s, range)) };
            let mut w = Writer::new(&t, &names);
            let end = end_of(&t);
            let others = sources(db, other_calls(db, &s, &found, u.call));
            let calls: Vec<Call> = u.call.map(|c| (&s, c)).into_iter().chain(others.iter().filter_map(|(t, at)| Some((t, call_at(t, *at)?)))).collect();
            let code = made(&s, &t, &mut w, what, name, &u, &calls, given, end)?;
            let mut edits = w.imports();
            if what == CONSTANT {
                edits.push(constant(&t, &code, t.body().iter().find(|b| b.is_function_def_stmt() || b.is_class_def_stmt()).map_or(end, Ranged::start)));
            } else {
                let has_break = end == TextSize::new(0) || t.text.as_str()[..end.to_usize()].ends_with('\n');
                let gap = if t.body().is_empty() { "" } else { "\n\n" };
                let after = if end.to_usize() < t.text.as_str().trim_end().len() { "\n\n" } else { "" };
                edits.push((TextRange::empty(end), format!("{}{gap}{code}{after}", if has_break { "" } else { "\n" })));
            }
            change.add(db, *to, relocate::with_order(&t, edits));
            let place = text::disk_path(db, *to).map(|p| p.file_name().unwrap_or("").to_string()).unwrap_or_default();
            Ok((change, if what == FUNCTION { note(place, name) } else { None }))
        }
        Missing::Member { class, name, is_class } => {
            let t = Source::new(db, class.file);
            let c = class_at(&t, class.name).ok_or("the class is not found")?;
            let mut w = Writer::new(&t, &names);
            let mut edits: Edits;
            if what == ATTRIBUTE {
                edits = attribute(db, &t, c, name, given, *is_class)?;
            } else {
                let u = use_at(&s, attribute_name(&s, range));
                let others = sources(db, other_calls(db, &s, &found, u.call));
                let calls: Vec<Call> = u.call.map(|c| (&s, c)).into_iter().chain(others.iter().filter_map(|(t, at)| Some((t, call_at(t, *at)?)))).collect();
                let code = method(&s, &t, &mut w, c, what, name, &u, &calls, *is_class)?;
                edits = w.imports();
                // After the method that uses it.
                let own = (class.file == file).then(|| c.body.iter().find(|b| b.is_function_def_stmt() && b.range().contains_range(range))).flatten();
                match own {
                    Some(b) => {
                        let indent = indent_of(&t, b.start()).unwrap_or("    ");
                        let end = t.line_end(b.end());
                        let has_break = t.str(TextRange::new(b.end(), end)).ends_with('\n');
                        let code: String = code.split_inclusive('\n').map(|l| if l.trim().is_empty() { l.to_string() } else { format!("{indent}{l}") }).collect();
                        edits.push((TextRange::empty(end), format!("{}\n{code}", if has_break { "" } else { "\n" })));
                    }
                    None => edits.extend(put_in(&t, c, &code, &[])?),
                }
            }
            change.add(db, class.file, relocate::with_order(&t, edits));
            Ok((change, if what == ATTRIBUTE { None } else { note(format!("`{}`", c.name), name) }))
        }
        Missing::Keyword { function, name, .. } => {
            let given = if given.is_empty() { format!("{name}=None") } else { given.to_string() };
            if !given.starts_with(name.as_str()) {
                return Err(format!("the call names it `{name}`"));
            }
            with_parameter(db, function, &given)
        }
    }
}

fn expression(text: &str) -> Result<(), String> {
    ruff_python_parser::parse_expression(text).map(|_| ()).map_err(|_| format!("`{text}` is not a value"))
}

/// Adds a parameter to a function, before those that have to stay last.
fn with_parameter(db: &ProjectDatabase, function: &Place, given: &str) -> Done {
    let offer = signature::offer(db, function.file, function.name).ok_or("the parameters of this function can't be changed")?;
    let now = offer.new_name.unwrap_or_default();
    let (list, result) = match now.rsplit_once(" -> ") {
        Some((l, r)) if l.matches(['(', '[']).count() == l.matches([')', ']']).count() => (l, format!(" -> {r}")),
        _ => (now.strip_prefix("-> ").map_or(now.as_str(), |_| ""), String::new()),
    };
    let mut all: Vec<&str> = signature::parts(list).into_iter().filter(|p| !p.is_empty()).collect();
    let at = all.iter().position(|p| p.starts_with("**")).unwrap_or(all.len());
    all.insert(at, given);
    signature::done(db, function.file, function.name, &format!("{}{result}", all.join(", ")))
}

fn parameter(db: &ProjectDatabase, s: &Source, n: &ast::ExprName, given: &str) -> Done {
    let a = around(s, n.range()).ok_or("no function is here")?;
    let f = a.functions.first().ok_or("no function is here")?;
    let given = if given.is_empty() { format!("{}=None", n.id) } else { given.to_string() };
    if !given.starts_with(n.id.as_str()) {
        return Err(format!("the code names it `{}`", n.id));
    }
    with_parameter(db, &Place { file: s.file, name: f.name.range() }, &given)
}

/// Where new functions of a module go: at the end, before what runs it as a program.
fn end_of(t: &Source) -> TextSize {
    let main = t.body().iter().find(|b| matches!(b, Stmt::If(i) if t.str(i.test.range()).starts_with("__name__")));
    match main {
        Some(m) => {
            let before = t.body().iter().rev().find(|b| b.end() <= m.start());
            before.map_or(t.line_start(m.start()), |b| t.line_end(b.end()))
        }
        None => text::size(t.text.as_str().len()),
    }
}

/// A line at the top of the module, after the imports and what stands with them.
fn constant(t: &Source, code: &str, before: TextSize) -> (TextRange, String) {
    let head = t.body().iter().take_while(|b| is_docstring(b) || matches!(b, Stmt::Import(_) | Stmt::ImportFrom(_) | Stmt::Assign(_) | Stmt::AnnAssign(_)) || matches!(b, Stmt::If(_) | Stmt::Try(_)));
    match head.filter(|b| b.end() <= before).last() {
        Some(b) => {
            let end = t.line_end(b.end());
            let has_break = t.str(TextRange::new(b.end(), end)).ends_with('\n');
            let gap = if matches!(b, Stmt::Assign(_) | Stmt::AnnAssign(_)) { "" } else { "\n" };
            let next = t.body().iter().find(|n| n.start() >= end);
            let after = if next.is_some_and(|n| t.str(TextRange::new(end, n.start())).matches('\n').count() < 1) { "\n" } else { "" };
            (TextRange::empty(end), format!("{}{gap}{code}{after}", if has_break { "" } else { "\n" }))
        }
        None => {
            let first = t.body().first().map_or(TextSize::new(0), |b| t.line_start(b.start()));
            (TextRange::empty(first), format!("{code}\n\n"))
        }
    }
}

struct Parameters {
    text: Vec<String>,
    names: Vec<String>,
}

fn sources(db: &ProjectDatabase, all: Vec<(File, TextRange)>) -> Vec<(Source<'_>, TextRange)> {
    all.into_iter().map(|(f, at)| (Source::new(db, f), at)).collect()
}

fn call_at<'a>(s: &'a Source, at: TextRange) -> Option<&'a ast::ExprCall> {
    nodes(s, at).into_iter().find_map(|n| if let AnyNodeRef::ExprCall(c) = n { Some(c).filter(|c| c.range() == at) } else { None })
}

/// More calls than this don't tell more.
const MANY: usize = 1000;

/// A call to what is made, and its file.
type Call<'a, 'db> = (&'a Source<'db>, &'a ast::ExprCall);

/// The other calls to what is missing, by file: they need parameters as well.
fn other_calls(db: &ProjectDatabase, s: &Source, found: &Missing, this: Option<&ast::ExprCall>) -> Vec<(File, TextRange)> {
    struct Finder<'n>(&'n str, Vec<(TextRange, Option<TextRange>)>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::ExprCall(c) = node {
                match &*c.func {
                    Expr::Name(n) if n.id == self.0 => self.1.push((c.range(), None)),
                    Expr::Attribute(a) if a.attr.as_str() == self.0 => self.1.push((c.range(), Some(a.attr.range()))),
                    _ => {}
                }
            }
            TraversalSignal::Traverse
        }
    }
    let Some(this) = this else { return vec![] };
    let (name, files): (&str, Vec<File>) = match found {
        Missing::Name(n) => (n.id.as_str(), vec![s.file]),
        Missing::Of(_, n) | Missing::Member { name: n, .. } => (n, db.project_files().filter(|f| source_text(db, *f).as_str().contains(n.as_str())).collect()),
        Missing::Keyword { .. } => return vec![],
    };
    let all = in_each(db, files, |db, file| {
        let t = Source::new(db, file);
        let mut f = Finder(name, vec![]);
        t.body().iter().for_each(|b| f.visit_stmt(b));
        let is_it = |(call, attribute): &(TextRange, Option<TextRange>)| {
            let at = attribute.unwrap_or(TextRange::at(call.start(), text::size(name.len())));
            match (found, missing(db, &t, at)) {
                (Missing::Name(_), Some(Missing::Name(_))) => true,
                (Missing::Of(a, _), Some(Missing::Of(b, n))) => *a == b && n == name,
                (Missing::Member { class: a, .. }, Some(Missing::Member { class: b, .. })) => a.file == b.file && a.name == b.name,
                _ => false,
            }
        };
        f.1.iter().filter(|c| is_it(c)).map(|c| (file, c.0)).collect::<Vec<_>>()
    });
    all.into_iter().flatten().filter(|(f, at)| *f != s.file || *at != this.range()).take(MANY).collect()
}

/// The first statement of a file that needs this name while the module loads.
fn early_use(db: &ProjectDatabase, s: &Source, name: &str) -> Option<usize> {
    struct Finder<'n>(&'n str, bool, bool);
    impl<'a> SourceOrderVisitor<'a> for Finder<'_> {
        fn visit_stmt(&mut self, b: &'a Stmt) {
            let Stmt::FunctionDef(f) = b else { return walk_stmt(self, b) };
            f.decorator_list.iter().for_each(|d| self.visit_expr(&d.expression));
            for p in &f.parameters {
                p.default().into_iter().for_each(|d| self.visit_expr(d));
                p.annotation().into_iter().for_each(|a| self.visit_annotation(a));
            }
            f.returns.iter().for_each(|r| self.visit_annotation(r));
        }
        fn visit_annotation(&mut self, e: &'a Expr) {
            if !self.1 {
                self.visit_expr(e);
            }
        }
        fn visit_expr(&mut self, e: &'a Expr) {
            match e {
                Expr::Lambda(_) => {}
                Expr::Name(n) => self.2 |= n.id == self.0,
                e => walk_expr(self, e),
            }
        }
    }
    let waits = crate::certain::annotations_wait(db, s.file);
    s.body().iter().position(|b| {
        let mut f = Finder(name, waits, false);
        f.visit_stmt(b);
        f.2
    })
}

/// The class around `self`.
fn class_of_self<'a>(s: &'a Source, e: &Expr) -> Option<&'a ast::StmtClassDef> {
    if !matches!(e, Expr::Name(n) if n.id == "self") {
        return None;
    }
    nodes(s, e.range()).into_iter().find_map(|n| if let AnyNodeRef::StmtClassDef(c) = n { Some(c) } else { None })
}

/// The type of a value, which is a name of its own for `self`: `Self` means something else elsewhere.
fn own_type(db: &ProjectDatabase, s: &Source, e: &Expr) -> Option<written::Written> {
    match class_of_self(s, e) {
        Some(c) => s.body().iter().any(|b| b.range() == c.range()).then(|| vec![format!("\u{1}{}\u{2}{}\u{3}", module(db, s).0, c.name)]),
        None => written::of_expression(&s.model, e).filter(|p| !p.iter().any(|p| p.contains("\u{2}Self\u{3}"))),
    }
}

/// Parameters for what the calls give.
fn parameters(db: &ProjectDatabase, calls: &[Call], t: &Source, w: &mut Writer, with_types: bool, spot: Spot, taken: &[&str]) -> Parameters {
    struct One<'a, 'db> {
        name: String,
        values: Vec<(&'a Source<'db>, &'a Expr)>,
        /// Not every call gives it.
        is_optional: bool,
    }
    let mut names: Vec<String> = taken.iter().map(|n| n.to_string()).collect();
    let mut free = |wish: String| {
        let wish = if is_identifier(&wish) && !is_python_builtin(&wish, 14, false) { wish } else { "value".to_string() };
        let name = std::iter::once(wish.clone()).chain((2..).map(|n| format!("{wish}_{n}"))).find(|n| !names.contains(n)).unwrap_or(wish);
        names.push(name.clone());
        name
    };
    let by_place = |c: &Call| c.1.arguments.args.iter().take_while(|e| !e.is_starred_expr()).count();
    let has_stars = |c: &Call| c.1.arguments.args.iter().any(Expr::is_starred_expr);
    let has_rest = |c: &Call| c.1.arguments.keywords.iter().any(|k| k.arg.is_none());
    fn by_name<'a>(c: &Call<'a, '_>) -> Vec<(String, &'a Expr)> {
        c.1.arguments.keywords.iter().filter_map(|k| Some((k.arg.as_ref()?.to_string(), &k.value))).collect()
    }
    let mut keywords: Vec<One> = Vec::new();
    for c in calls {
        for (n, e) in by_name(c) {
            match keywords.iter_mut().find(|k| k.name == n) {
                Some(k) => k.values.push((c.0, e)),
                None => keywords.push(One { name: n, values: vec![(c.0, e)], is_optional: false }),
            }
        }
    }
    for k in &mut keywords {
        k.is_optional = calls.iter().any(|c| !has_rest(c) && by_name(c).iter().all(|(n, _)| *n != k.name));
    }
    let many = calls.iter().map(|c| if has_stars(c) { by_place(c) } else { usize::MAX }).chain([calls.iter().map(by_place).max().unwrap_or(0)]).min().unwrap_or(0);
    let mut places: Vec<One> = Vec::new();
    for i in 0..many {
        let mut values: Vec<(&Source, &Expr)> = calls.iter().filter(|c| by_place(c) > i).map(|c| (c.0, &c.1.arguments.args[i])).collect();
        // What another call names there: `f(1, 2)` and `f(1, rate=2)`.
        let named = calls.iter().filter(|c| by_place(c) == i).find_map(|c| by_name(c).into_iter().next()).map(|(n, _)| n);
        // The same name says more than the place.
        let same = suggested(values[0].1);
        let named = if keywords.iter().any(|k| k.name == same) { Some(same) } else { named };
        let named = named.filter(|n| calls.iter().all(|c| by_place(c) <= i || by_name(c).iter().all(|(m, _)| m != n)));
        let mut is_optional = calls.iter().any(|c| by_place(c) <= i && !has_stars(c) && !has_rest(c) && named.is_none());
        let name = match named.and_then(|n| keywords.iter().position(|k| k.name == n)) {
            Some(at) => {
                let k = keywords.remove(at);
                is_optional = calls.iter().any(|c| by_place(c) <= i && by_name(c).iter().all(|(m, _)| *m != k.name));
                values.extend(k.values);
                free(k.name)
            }
            None => {
                let wish = class_of_self(values[0].0, values[0].1).map_or_else(|| suggested(values[0].1), |c| relocate::snake(c.name.as_str()));
                free(if keywords.iter().any(|k| k.name == wish) { wish + "_value" } else { wish })
            }
        };
        places.push(One { name, values, is_optional: is_optional || places.last().is_some_and(|p| p.is_optional) });
    }
    let mut out = Parameters { text: vec![], names: vec![] };
    let mut write = |out: &mut Parameters, p: &One| {
        let of = |(s, e): &(&Source, &Expr)| own_type(db, s, e).filter(|p| s.file == t.file || !p.iter().any(|p| p.contains("\u{1}\u{2}")));
        let parts: Option<Vec<_>> = if with_types { p.values.iter().map(of).collect() } else { None };
        // `None` alone says that it can be something else at other times.
        let mut parts = parts.map(written::union).filter(|p| *p != ["None"] && p.len() <= 4);
        if let Some(parts) = parts.as_mut().filter(|w| p.is_optional && w.last().is_none_or(|l| l != "None")) {
            parts.push("None".to_string());
        }
        let ty = parts.and_then(|p| w.text(&p, spot));
        out.names.push(p.name.clone());
        out.text.push(match (ty, p.is_optional) {
            (Some(ty), true) => format!("{}: {ty} = None", p.name),
            (Some(ty), false) => format!("{}: {ty}", p.name),
            (None, true) => format!("{}=None", p.name),
            (None, false) => p.name.clone(),
        });
    };
    let is_open = places.last().is_some_and(|p| p.is_optional);
    places.iter().for_each(|p| write(&mut out, p));
    keywords.sort_by_key(|k| k.is_optional);
    if calls.iter().any(has_stars) {
        let name = free("args".to_string());
        out.text.push(format!("*{name}"));
        out.names.push(name);
    } else if is_open && keywords.iter().any(|k| !k.is_optional) {
        out.text.push("*".to_string());
    }
    keywords.iter().for_each(|k| write(&mut out, k));
    if calls.iter().any(has_rest) {
        let name = free("kwargs".to_string());
        out.text.push(format!("**{name}"));
        out.names.push(name);
    }
    out
}

/// A name for a parameter, after the value it gets.
fn suggested(e: &Expr) -> String {
    match e {
        Expr::Name(n) if is_class_name(&n.id) => relocate::snake(&n.id) + "_class",
        Expr::Name(n) => n.id.trim_start_matches('_').to_lowercase(),
        Expr::Attribute(a) => a.attr.trim_start_matches('_').to_lowercase(),
        Expr::NumberLiteral(_) => "number".to_string(),
        Expr::Lambda(_) => "function".to_string(),
        Expr::List(_) | Expr::ListComp(_) | Expr::Tuple(_) | Expr::Set(_) => "items".to_string(),
        Expr::Dict(_) | Expr::DictComp(_) => "values".to_string(),
        Expr::BooleanLiteral(_) => "flag".to_string(),
        Expr::BytesLiteral(_) => "data".to_string(),
        Expr::BinOp(b) if matches!(&*b.left, Expr::Name(_) | Expr::Attribute(_)) => suggested(&b.left),
        e => crate::extract::suggested(e),
    }
}

fn is_in_type_block(code: &str) -> bool {
    code.starts_with(['"', '\''])
}

/// The code of a function, class or constant of a module.
#[allow(clippy::too_many_arguments)]
fn made(s: &Source, t: &Source, w: &mut Writer, what: &str, name: &str, u: &Use, calls: &[Call], given: &str, at: TextSize) -> Result<String, String> {
    let step = unit(if t.body().is_empty() { s } else { t });
    let is_typed = annotation::is_typed(t) || u.is_typed || t.file != s.file && annotation::is_typed(s) && !t.body().iter().any(|b| b.is_function_def_stmt());
    let spot = Spot { at, is_read: false };
    match what {
        CONSTANT => {
            expression(given)?;
            Ok(format!("{name} = {given}\n"))
        }
        CLASS => {
            if u.is_exception || is_error_name(name) {
                return Ok(format!("class {name}(Exception):\n{step}pass\n"));
            }
            let p = parameters(t.db, calls, t, w, is_typed, spot, &["self"]);
            if p.names.is_empty() {
                return Ok(format!("class {name}:\n{step}pass\n"));
            }
            let result = if is_typed { " -> None" } else { "" };
            let list = std::iter::once("self".to_string()).chain(p.text.iter().cloned()).collect::<Vec<_>>().join(", ");
            let sets: String = p.names.iter().map(|n| format!("{step}{step}self.{n} = {n}\n")).collect();
            Ok(format!("class {name}:\n{step}def __init__({list}){result}:\n{sets}"))
        }
        _ if u.is_decorator && u.call.is_none() => Ok(format!("def {name}(function):\n{step}return function\n")),
        _ => {
            let p = parameters(t.db, calls, t, w, is_typed, spot, &[]);
            Ok(format!("{}def {name}({}){}:\n{step}raise NotImplementedError\n", if u.is_async { "async " } else { "" }, p.text.join(", "), result(s, t, u, is_typed)))
        }
    }
}

/// ` -> bool`, where the call tells it. What it says of the file it stands in fits only there.
fn result(s: &Source, t: &Source, u: &Use, is_typed: bool) -> String {
    let known = u.result.as_ref().filter(|r| is_typed && !matches!(r.as_str(), "None" if u.call.is_none()) && (s.file == t.file || matches!(r.as_str(), "None" | "bool" | "str" | "int")) && !is_in_type_block(r));
    known.map(|r| format!(" -> {r}")).unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
fn method(s: &Source, t: &Source, w: &mut Writer, c: &ast::StmtClassDef, what: &str, name: &str, u: &Use, calls: &[Call], is_class: bool) -> Result<String, String> {
    let step = unit(t);
    let is_typed = annotation::is_typed(t) || u.is_typed;
    let (receiver, head) = match (what, is_class) {
        (PROPERTY, _) => ("self", "@property\n"),
        (_, true) => ("cls", "@classmethod\n"),
        _ => ("self", ""),
    };
    let spot = Spot { at: c.body.last().map_or(c.end(), Ranged::start), is_read: false };
    let p = parameters(t.db, calls, t, w, is_typed, spot, &[receiver]);
    let list = std::iter::once(receiver.to_string()).chain(p.text).collect::<Vec<_>>().join(", ");
    Ok(format!("{head}{}def {name}({list}){}:\n{step}raise NotImplementedError\n", if u.is_async { "async " } else { "" }, result(s, t, u, is_typed)))
}

/// Sets an attribute in `__init__`, or in the class where that has none.
fn attribute(db: &ProjectDatabase, t: &Source, c: &ast::StmtClassDef, name: &str, given: &str, is_class: bool) -> Result<Edits, String> {
    let kind = kind_of(db, t, c);
    if kind == Kind::Fields {
        let line = format!("{name}: {given}");
        ruff_python_parser::parse_module(&line).map_err(|_| format!("`{given}` is not a type, or a type with a value"))?;
        return after_fields(t, c, &line);
    }
    expression(given)?;
    if kind == Kind::Enum || is_class {
        return after_fields(t, c, &format!("{name} = {given}"));
    }
    let init = c.body.iter().find_map(|b| b.as_function_def_stmt().filter(|f| f.name.as_str() == "__init__"));
    let Some(init) = init else { return after_fields(t, c, &format!("{name} = {given}")) };
    let me = init.parameters.iter().next().map_or("self", |p| p.name().as_str());
    let last = init.body.last().ok_or("`__init__` has no code")?;
    let line = format!("{me}.{name} = {given}");
    let Some(indent) = indent_of(t, last.start()) else {
        return Err(format!("{}: `__init__` stands in one line", t.place(last.start())));
    };
    if matches!(last, Stmt::Pass(_)) {
        return Ok(vec![(last.range(), line)]);
    }
    if matches!(last, Stmt::Return(_) | Stmt::Raise(_)) {
        return Ok(vec![(TextRange::empty(last.start()), format!("{line}\n{indent}"))]);
    }
    let end = t.line_end(last.end());
    let has_break = t.str(TextRange::new(last.end(), end)).ends_with('\n');
    Ok(vec![(TextRange::empty(end), format!("{}{indent}{line}\n", if has_break { "" } else { "\n" }))])
}

/// A line of the class body, below the last variable there, or above everything but the docstring.
fn after_fields(t: &Source, c: &ast::StmtClassDef, line: &str) -> Result<Edits, String> {
    let first = c.body.first().ok_or("the class has no body")?;
    let Some(indent) = indent_of(t, first.start()) else {
        return put_in(t, c, &format!("{line}\n"), &[]);
    };
    if let [only] = c.body.as_slice()
        && (only.is_pass_stmt() || matches!(only, Stmt::Expr(e) if e.value.is_ellipsis_literal_expr()))
    {
        return Ok(vec![(only.range(), line.to_string())]);
    }
    let last = c.body.iter().rev().find(|b| matches!(b, Stmt::Assign(_) | Stmt::AnnAssign(_))).or_else(|| c.body.first().filter(|b| is_docstring(b)));
    Ok(vec![match last {
        Some(b) => {
            let end = t.line_end(b.end());
            let has_break = t.str(TextRange::new(b.end(), end)).ends_with('\n');
            (TextRange::empty(end), format!("{}{}{indent}{line}\n", if has_break { "" } else { "\n" }, if is_docstring(b) { "\n" } else { "" }))
        }
        None => (TextRange::empty(first_line(t, first)), format!("{indent}{line}\n\n")),
    }])
}

fn first_line(t: &Source, b: &Stmt) -> TextSize {
    t.line_start(b.start())
}
