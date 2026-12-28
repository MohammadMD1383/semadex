//! What a package offers to those who use it, read from the text of its files: nothing has to be installed, and an old
//! version can come from git.

use crate::imports::{absolute, last, package_of};
use crate::cycles;
use rayon::prelude::*;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, walk_expr, walk_stmt};
use ruff_python_ast::visitor::transformer::Transformer;
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_python_codegen::{Generator, Indentation};
use ruff_source_file::LineEnding;
use ruff_text_size::{Ranged, TextSize};
use std::collections::{BTreeMap, BTreeSet};

/// Names are handed on by other modules, but not by more than this.
const FAR: usize = 12;

/// A type: its members if it is a union, spelled alike however the file writes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type {
    pub text: String,
    pub members: Vec<Name>,
}

/// `list[int]` is `list` with `int`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub name: String,
    pub of: Vec<Type>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Position,
    Both,
    Keyword,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub by: By,
    pub default: Option<String>,
    pub ty: Option<Type>,
}

#[derive(Debug, Clone, Default)]
pub struct Signature {
    pub params: Vec<Param>,
    pub takes_more: bool,
    pub takes_other_names: bool,
    pub returns: Option<Type>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Static,
    OfClass,
    Property,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub kind: Kind,
    /// More than one with `@overload`.
    pub signatures: Vec<Signature>,
    pub is_async: bool,
    pub is_abstract: bool,
    pub is_deprecated: bool,
    /// Used in a `with`.
    pub is_context: bool,
    pub can_be_set: bool,
    /// A decorator makes something else of it.
    pub is_turned: bool,
    is_overload: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Variable {
    pub ty: Option<Type>,
    /// Where it is short and written out.
    pub value: Option<String>,
    /// Another name for something else, as `a.b`.
    alias: Option<String>,
}

#[derive(Debug, Clone)]
pub enum What {
    Function(Function),
    Class(Box<Class>),
    Variable(Variable),
    Import { module: String, item: Option<String>, is_export: bool },
}

#[derive(Debug, Clone)]
pub struct Item {
    pub what: What,
    pub at: TextSize,
}

/// Which fields become parameters of the constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fields {
    None,
    InOrder,
    ByName,
}

#[derive(Debug, Clone)]
pub struct Class {
    bases: Vec<String>,
    pub members: BTreeMap<String, Item>,
    fields: Vec<Param>,
    made_of_fields: Fields,
    pub is_final: bool,
    pub is_deprecated: bool,
}

#[derive(Debug, Default)]
pub struct Module {
    pub file: String,
    is_init: bool,
    globals: BTreeMap<String, Item>,
    stars: Vec<String>,
    offered: Option<Vec<String>>,
    /// With `__getattr__` it may have any name.
    gives_any: bool,
    pub is_broken: bool,
}

/// What a name turns out to be.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Origin {
    Here(Key),
    Module(String),
    /// From another package, or nothing that can be read.
    Outside(String),
    Missing,
}

/// Module and name.
pub type Key = (String, String);

#[derive(Debug, Default)]
pub struct Api {
    pub modules: BTreeMap<String, Module>,
    ways: std::sync::OnceLock<BTreeMap<Key, Vec<Key>>>,
}

/// The class and what it inherits from, the nearest first, and what comes from elsewhere.
pub struct Ancestors<'a> {
    pub ours: Vec<(Key, &'a Class)>,
    pub outside: BTreeSet<String>,
}

/// The same whatever quotes the file has.
struct Quotes;

impl Transformer for Quotes {
    fn visit_string_literal(&self, s: &mut ast::StringLiteral) {
        s.flags = ast::StringLiteralFlags::empty();
    }
}

fn code(e: &Expr) -> String {
    let mut e = e.clone();
    Quotes.visit_expr(&mut e);
    Generator::new(&Indentation::default(), LineEnding::default()).expr(&e)
}

/// `a.b.c`.
fn dotted(e: &Expr) -> Option<String> {
    match e {
        Expr::Name(n) => Some(n.id.to_string()),
        Expr::Attribute(a) => Some(format!("{}.{}", dotted(&a.value)?, a.attr)),
        _ => None,
    }
}

impl Type {
    fn new(e: &Expr) -> Type {
        let mut members = Vec::new();
        Self::add(e, &mut members);
        let mut unique: Vec<Name> = Vec::new();
        for m in members {
            if !unique.contains(&m) {
                unique.push(m);
            }
        }
        let text = match e {
            Expr::StringLiteral(s) => s.value.to_str().to_string(),
            e => code(e),
        };
        Type { text, members: unique }
    }

    fn add(e: &Expr, out: &mut Vec<Name>) {
        let plain = |name: &str| Name { name: name.to_string(), of: vec![] };
        match e {
            Expr::StringLiteral(s) => match ruff_python_parser::parse_expression(s.value.to_str()) {
                Ok(p) => Self::add(p.expr(), out),
                Err(_) => out.push(plain(s.value.to_str())),
            },
            Expr::BinOp(b) if b.op == ast::Operator::BitOr => {
                Self::add(&b.left, out);
                Self::add(&b.right, out);
            }
            Expr::NoneLiteral(_) => out.push(plain("None")),
            // What a `Callable` takes.
            Expr::List(l) => out.push(Name { name: format!("{} values", l.elts.len()), of: l.elts.iter().map(Type::new).collect() }),
            Expr::Subscript(s) => {
                let name = dotted(&s.value).unwrap_or_else(|| code(&s.value));
                let given: Vec<&Expr> = match &*s.slice {
                    Expr::Tuple(t) => t.elts.iter().collect(),
                    e => vec![e],
                };
                match last(&name) {
                    "Optional" => {
                        given.iter().for_each(|e| Self::add(e, out));
                        out.push(plain("None"));
                    }
                    "Union" => given.iter().for_each(|e| Self::add(e, out)),
                    "Annotated" | "Final" | "ClassVar" | "Required" | "NotRequired" | "ReadOnly" | "InitVar" => given.iter().take(1).for_each(|e| Self::add(e, out)),
                    "Literal" => out.extend(given.iter().map(|e| plain(&format!("Literal[{}]", code(e))))),
                    name => out.push(Name { name: spelled(name), of: given.iter().map(|e| Type::new(e)).collect() }),
                }
            }
            e if dotted(e).is_some_and(|n| matches!(last(&n), "Final" | "ClassVar")) => out.push(plain("Any")),
            e => out.push(plain(&dotted(e).map_or_else(|| code(e), |n| spelled(last(&n))))),
        }
    }

    /// Whether everything that `other` allows is allowed here.
    pub fn has(&self, other: &Type) -> bool {
        other.members.iter().all(|o| self.members.iter().any(|m| m.takes(o)))
    }
}

/// `typing.List` and `list` are the same.
fn spelled(name: &str) -> String {
    match name {
        "List" | "Dict" | "Set" | "Tuple" | "Type" | "FrozenSet" => name.to_lowercase(),
        "Text" => "str".into(),
        "AbstractSet" => "Set".into(),
        "ContextManager" | "AsyncContextManager" => format!("Abstract{name}"),
        n => n.into(),
    }
}

impl Name {
    fn takes(&self, other: &Name) -> bool {
        const LISTS: &[&str] = &["list", "tuple", "Sequence", "MutableSequence", "deque"];
        const SETS: &[&str] = &["set", "frozenset", "Set", "MutableSet"];
        const MAPS: &[&str] = &["dict", "Mapping", "MutableMapping", "OrderedDict", "defaultdict"];
        // `T` and `_T_co` stand for anything.
        let is_variable = |n: &str| n == "AnyStr" || n.trim_start_matches('_').split('_').next().is_some_and(|t| t.len() == 1 && t.chars().all(char::is_uppercase));
        let is_any = |n: &str| matches!(n, "Any" | "object") || is_variable(n);
        if is_any(&self.name) || other.name == "Any" || is_variable(&other.name) {
            return true;
        }
        let o = other.name.as_str();
        let is_above = match self.name.as_str() {
            n if n == o => true,
            "float" => o == "int",
            "complex" => matches!(o, "int" | "float"),
            "Sequence" => LISTS.contains(&o),
            "MutableSequence" => matches!(o, "list" | "deque"),
            "Mapping" => MAPS.contains(&o),
            "MutableMapping" => MAPS.contains(&o) && o != "Mapping",
            "Set" => SETS.contains(&o),
            "MutableSet" => o == "set",
            "Iterable" => [LISTS, SETS, MAPS].iter().any(|l| l.contains(&o)) || matches!(o, "Collection" | "Iterator" | "Generator" | "KeysView" | "ValuesView" | "ItemsView"),
            "Collection" => [LISTS, SETS, MAPS].iter().any(|l| l.contains(&o)),
            "Iterator" => o == "Generator",
            "AsyncIterator" => o == "AsyncGenerator",
            "AsyncIterable" => matches!(o, "AsyncIterator" | "AsyncGenerator"),
            "Awaitable" => o == "Coroutine",
            _ => false,
        };
        // `Sequence[A]` takes `tuple[A, ...]` and `Iterable[A]` a `dict[A, B]`, so only what both have says something.
        is_above && self.of.iter().zip(&other.of).all(|(a, b)| a.has(b))
    }
}

/// The statements that run when a body does, also those in `if` and `try`, except what is there only for type checkers.
fn all<'a>(body: &'a [Stmt], out: &mut Vec<&'a Stmt>) {
    for s in body {
        match s {
            Stmt::If(i) => {
                if !cycles::is_for_types_only(&i.test) {
                    all(&i.body, out);
                }
                i.elif_else_clauses.iter().for_each(|c| all(&c.body, out));
            }
            Stmt::Try(t) => {
                all(&t.body, out);
                t.handlers.iter().for_each(|ast::ExceptHandler::ExceptHandler(h)| all(&h.body, out));
                all(&t.orelse, out);
                all(&t.finalbody, out);
            }
            Stmt::With(w) => all(&w.body, out),
            s => out.push(s),
        }
    }
}

fn decorators(list: &[ast::Decorator]) -> Vec<String> {
    list.iter()
        .filter_map(|d| match &d.expression {
            Expr::Call(c) => dotted(&c.func),
            e => dotted(e),
        })
        .collect()
}

/// `warnings.warn("…", DeprecationWarning)` whatever the arguments.
fn warns(body: &[Stmt]) -> bool {
    body.iter().any(|s| match s {
        Stmt::Expr(e) => match &*e.value {
            Expr::Call(c) => {
                let is_deprecation = |e: &Expr| dotted(e).is_some_and(|n| n.contains("Deprecat"));
                dotted(&c.func).is_some_and(|n| last(&n).starts_with("warn")) && (c.arguments.args.iter().any(is_deprecation) || c.arguments.keywords.iter().any(|k| is_deprecation(&k.value)))
            }
            _ => false,
        },
        _ => false,
    })
}

fn signature(p: &ast::Parameters, returns: Option<&Expr>, skips_first: bool) -> Signature {
    let of = |by: By| {
        move |p: &ast::ParameterWithDefault| {
            let name = p.parameter.name.to_string();
            // Before Python had `/`, two underscores said the same.
            let by = if by == By::Both && name.starts_with("__") && !name.ends_with("__") { By::Position } else { by };
            Param { name, by, default: p.default.as_deref().map(code), ty: p.parameter.annotation.as_deref().map(Type::new) }
        }
    };
    let mut params: Vec<Param> = p.posonlyargs.iter().map(of(By::Position)).chain(p.args.iter().map(of(By::Both))).collect();
    if skips_first && !params.is_empty() {
        params.remove(0);
    }
    params.extend(p.kwonlyargs.iter().map(of(By::Keyword)));
    Signature { params, takes_more: p.vararg.is_some(), takes_other_names: p.kwarg.is_some(), returns: returns.map(Type::new) }
}

fn function(f: &ast::StmtFunctionDef, in_class: bool) -> Function {
    let by = decorators(&f.decorator_list);
    let has = |names: &[&str]| by.iter().any(|d| names.contains(&last(d)));
    let kind = if !in_class {
        Kind::Plain
    } else if has(&["staticmethod"]) {
        Kind::Static
    } else if has(&["classmethod"]) || matches!(f.name.as_str(), "__new__" | "__init_subclass__" | "__class_getitem__") {
        Kind::OfClass
    } else if by.iter().any(|d| last(d).ends_with("property")) {
        Kind::Property
    } else {
        Kind::Plain
    };
    Function {
        kind,
        signatures: vec![signature(&f.parameters, f.returns.as_deref(), in_class && kind != Kind::Static)],
        is_async: f.is_async,
        is_abstract: has(&["abstractmethod", "abstractproperty"]),
        is_deprecated: has(&["deprecated"]) || warns(&f.body),
        is_context: has(&["contextmanager", "asynccontextmanager"]),
        can_be_set: false,
        is_turned: has(&["command", "group", "fixture", "pass_context", "pass_obj"]),
        is_overload: has(&["overload"]),
    }
}

/// `self.x = …` in the methods of a class.
struct Own<'a> {
    me: &'a str,
    found: Vec<(String, Item)>,
}

impl Own<'_> {
    fn target(&mut self, e: &Expr, ty: Option<&Expr>) {
        match e {
            Expr::Attribute(a) if matches!(&*a.value, Expr::Name(n) if n.id == *self.me) => {
                let what = What::Variable(Variable { ty: ty.map(Type::new), ..Variable::default() });
                self.found.push((a.attr.to_string(), Item { what, at: a.attr.start() }));
            }
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.target(e, None)),
            _ => {}
        }
    }
}

impl<'a> SourceOrderVisitor<'a> for Own<'_> {
    fn visit_stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::Assign(a) => a.targets.iter().for_each(|t| self.target(t, None)),
            Stmt::AnnAssign(a) => self.target(&a.target, Some(&a.annotation)),
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => return,
            _ => {}
        }
        walk_stmt(self, s);
    }

    fn visit_expr(&mut self, e: &'a Expr) {
        if !matches!(e, Expr::Lambda(_)) {
            walk_expr(self, e);
        }
    }
}

fn variable(value: Option<&Expr>, ty: Option<&Expr>) -> Variable {
    let is_short = |e: &Expr| match e {
        Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::BytesLiteral(_) | Expr::BooleanLiteral(_) | Expr::NoneLiteral(_) => true,
        Expr::UnaryOp(u) => u.operand.is_number_literal_expr(),
        _ => false,
    };
    Variable { ty: ty.map(Type::new), value: value.filter(|v| is_short(v)).map(code).filter(|v| v.len() <= 60), alias: value.and_then(dotted) }
}

/// `field(default=1)`: whether it is a parameter, only by name, and its default.
fn field(value: Option<&Expr>, by_name: bool) -> Option<(Option<String>, bool)> {
    let Some(v) = value else { return Some((None, by_name)) };
    let Expr::Call(c) = v else { return Some((Some(code(v)), by_name)) };
    if !dotted(&c.func).is_some_and(|n| matches!(last(&n), "field" | "Field" | "ib" | "attrib" | "mapped_column" | "PrivateAttr")) {
        return Some((Some(code(v)), by_name));
    }
    let given = |name: &str| c.arguments.find_keyword(name).map(|k| &k.value);
    let is = |name: &str, yes: bool| given(name).is_some_and(|v| matches!(v, Expr::BooleanLiteral(b) if b.value == yes));
    if is("init", false) {
        return None;
    }
    let first = c.arguments.args.first().filter(|e| !e.is_ellipsis_literal_expr());
    let default = given("default").or(first).filter(|e| !e.is_ellipsis_literal_expr()).map(code);
    let made = given("default_factory").or(given("factory")).map(|f| format!("{}()", code(f)));
    Some((default.or(made), by_name && !is("kw_only", false) || is("kw_only", true)))
}

fn put(all: &mut BTreeMap<String, Item>, name: &str, new: Item) {
    let Some(old) = all.get_mut(name) else {
        all.insert(name.to_string(), new);
        return;
    };
    match (&mut old.what, new.what) {
        (What::Function(a), What::Function(b)) if a.is_overload => {
            // Of overloads the implementation is nobody's business.
            if b.is_overload {
                a.signatures.extend(b.signatures);
            }
            a.is_deprecated &= b.is_deprecated;
        }
        // `try: from a import b except ImportError: b = None`.
        (What::Variable(v), new @ (What::Function(_) | What::Class(_) | What::Import { .. })) if v.ty.is_none() => old.what = new,
        _ => {}
    }
}

fn class(c: &ast::StmtClassDef) -> Class {
    let by = decorators(&c.decorator_list);
    let has = |names: &[&str]| by.iter().any(|d| names.contains(&last(d)));
    let bases: Vec<String> = c.bases().iter().filter_map(|b| dotted(if let Expr::Subscript(s) = b { &s.value } else { b })).collect();
    let is_a = |names: &[&str]| bases.iter().any(|b| names.contains(&last(b)));
    let with = |name: &str| {
        c.decorator_list.iter().any(|d| match &d.expression {
            Expr::Call(call) => call.arguments.find_keyword(name).is_some_and(|k| matches!(&k.value, Expr::BooleanLiteral(b) if b.value)),
            _ => false,
        })
    };
    let made_of_fields = if has(&["dataclass", "define", "frozen", "mutable"]) || is_a(&["NamedTuple"]) {
        Fields::InOrder
    } else if is_a(&["BaseModel", "BaseSettings"]) {
        Fields::ByName
    } else {
        Fields::None
    };
    let mut only_by_name = with("kw_only") || made_of_fields == Fields::ByName;
    let (mut members, mut fields) = (BTreeMap::new(), Vec::new());
    let mut list = Vec::new();
    all(&c.body, &mut list);
    let mut own: Vec<(String, Item)> = Vec::new();
    for s in list {
        match s {
            Stmt::FunctionDef(f) => {
                let sets = f.decorator_list.iter().find_map(|d| match &d.expression {
                    Expr::Attribute(a) if matches!(a.attr.as_str(), "setter" | "deleter" | "getter") => Some(a.attr.as_str() == "setter"),
                    _ => None,
                });
                if let Some(sets) = sets {
                    if sets && let Some(Item { what: What::Function(p), .. }) = members.get_mut(f.name.as_str()) {
                        p.can_be_set = true;
                    }
                    continue;
                }
                let new = function(f, true);
                if let Some(me) = f.parameters.iter_non_variadic_params().next().filter(|_| new.kind != Kind::Static) {
                    let mut o = Own { me: me.name().as_str(), found: vec![] };
                    o.visit_body(&f.body);
                    own.extend(o.found);
                }
                put(&mut members, f.name.as_str(), Item { what: What::Function(new), at: f.name.start() });
            }
            Stmt::ClassDef(c) => put(&mut members, c.name.as_str(), Item { what: What::Class(Box::new(class(c))), at: c.name.start() }),
            Stmt::Assign(a) => {
                for t in &a.targets {
                    if let Expr::Name(n) = t {
                        put(&mut members, n.id.as_str(), Item { what: What::Variable(variable(Some(&a.value), None)), at: n.start() });
                    }
                }
            }
            Stmt::AnnAssign(a) => {
                let Expr::Name(n) = &*a.target else { continue };
                let about = dotted(if let Expr::Subscript(s) = &*a.annotation { &s.value } else { &a.annotation }).unwrap_or_default();
                if last(&about) == "KW_ONLY" {
                    only_by_name = true;
                    continue;
                }
                if last(&about) != "ClassVar"
                    && !(made_of_fields == Fields::ByName && (n.id.starts_with('_') || n.id == "model_config"))
                    && let Some((default, by_name)) = field(a.value.as_deref(), only_by_name)
                {
                    let by = if by_name { By::Keyword } else { By::Both };
                    fields.push(Param { name: n.id.to_string(), by, default, ty: Some(Type::new(&a.annotation)) });
                }
                if last(&about) != "InitVar" {
                    put(&mut members, n.id.as_str(), Item { what: What::Variable(variable(a.value.as_deref(), Some(&a.annotation))), at: n.start() });
                }
            }
            _ => {}
        }
    }
    for (name, item) in own {
        members.entry(name).or_insert(item);
    }
    let is_deprecated = has(&["deprecated"]) || matches!(members.get("__init__"), Some(Item { what: What::Function(f), .. }) if f.is_deprecated);
    Class { bases, members, fields, made_of_fields, is_final: has(&["final"]), is_deprecated }
}

/// What a file has, as the module of this name.
pub fn module(text: &str, name: &str, file: String) -> Module {
    let is_init = file.rsplit(['/', '\\']).next().is_some_and(|f| f.starts_with("__init__."));
    let parsed = ruff_python_parser::parse_unchecked_source(text, if file.ends_with(".pyi") { ast::PySourceType::Stub } else { ast::PySourceType::Python });
    let body = &parsed.syntax().body;
    let mut m = Module { is_init, file, offered: crate::names::offered(body), is_broken: !parsed.errors().is_empty(), ..Module::default() };
    let package = package_of(name, is_init);
    let mut list = Vec::new();
    all(body, &mut list);
    for s in list {
        match s {
            Stmt::Import(i) => {
                for a in &i.names {
                    let (name, module) = match &a.asname {
                        Some(n) => (n.as_str(), a.name.as_str()),
                        None => (a.name.split('.').next().unwrap_or(""), a.name.split('.').next().unwrap_or("")),
                    };
                    let what = What::Import { module: module.to_string(), item: None, is_export: false };
                    put(&mut m.globals, name, Item { what, at: a.start() });
                }
            }
            Stmt::ImportFrom(i) => {
                let Some(from) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), package) else { continue };
                for a in &i.names {
                    if a.name.as_str() == "*" {
                        m.stars.push(from.clone());
                        continue;
                    }
                    let name = a.asname.as_ref().unwrap_or(&a.name).as_str();
                    let is_export = a.asname.as_ref().is_some_and(|n| n == &a.name);
                    put(&mut m.globals, name, Item { what: What::Import { module: from.clone(), item: Some(a.name.to_string()), is_export }, at: a.start() });
                }
            }
            Stmt::FunctionDef(f) if f.name.as_str() == "__getattr__" => m.gives_any = true,
            Stmt::FunctionDef(f) => put(&mut m.globals, f.name.as_str(), Item { what: What::Function(function(f, false)), at: f.name.start() }),
            Stmt::ClassDef(c) => put(&mut m.globals, c.name.as_str(), Item { what: What::Class(Box::new(class(c))), at: c.name.start() }),
            Stmt::Assign(a) => {
                // What only typing and logging need.
                let is_helper = matches!(&*a.value, Expr::Call(c) if dotted(&c.func).is_some_and(|n| matches!(last(&n), "TypeVar" | "ParamSpec" | "TypeVarTuple" | "getLogger" | "NewType")));
                m.gives_any |= a.targets.iter().any(|t| matches!(t, Expr::Name(n) if n.id == "__getattr__"));
                for t in a.targets.iter().filter(|_| !is_helper) {
                    if let Expr::Name(n) = t {
                        put(&mut m.globals, n.id.as_str(), Item { what: What::Variable(variable(Some(&a.value), None)), at: n.start() });
                    }
                }
            }
            Stmt::AnnAssign(a) => {
                if let Expr::Name(n) = &*a.target {
                    put(&mut m.globals, n.id.as_str(), Item { what: What::Variable(variable(a.value.as_deref(), Some(&a.annotation))), at: n.start() });
                }
            }
            Stmt::TypeAlias(t) => {
                if let Expr::Name(n) = &*t.name {
                    put(&mut m.globals, n.id.as_str(), Item { what: What::Variable(Variable::default()), at: n.start() });
                }
            }
            _ => {}
        }
    }
    m
}

fn is_private(name: &str) -> bool {
    name.starts_with('_') && !(name.starts_with("__") && name.ends_with("__"))
}

/// Whether others are meant to import it.
pub fn is_public_module(name: &str) -> bool {
    let mut parts = name.split('.');
    !parts.clone().next().is_some_and(|top| crate::graph::NOT_OFFERED.contains(&top))
        && !parts.any(|p| p.starts_with('_') || matches!(p, "tests" | "conftest" | "migrations" | "locale") || p.starts_with("test_"))
}

impl Api {
    /// Files by the names of their modules.
    pub fn new(files: Vec<(String, String, String)>) -> Api {
        let read: Vec<(String, Module)> = files
            .into_par_iter()
            .map(|(name, file, text)| {
                let m = module(&text, &name, file);
                (name, m)
            })
            .collect();
        let mut api = Api::default();
        for (name, m) in read {
            // Code says more than a stub beside it.
            if m.file.ends_with(".pyi") && api.modules.contains_key(&name) {
                continue;
            }
            api.modules.insert(name, m);
        }
        api
    }

    pub fn item(&self, key: &Key) -> Option<&Item> {
        self.modules.get(&key.0)?.globals.get(&key.1)
    }

    pub fn origin(&self, module: &str, name: &str) -> Origin {
        self.follow(module, name, FAR)
    }

    fn follow(&self, module: &str, name: &str, far: usize) -> Origin {
        let full = || format!("{module}.{name}");
        let Some(m) = self.modules.get(module).filter(|_| far > 0) else { return Origin::Outside(full()) };
        // Something that is named here has to be there, even if we can't find it.
        let found = |o: Origin| if o == Origin::Missing { Origin::Outside(full()) } else { o };
        match m.globals.get(name).map(|i| &i.what) {
            Some(What::Import { module: from, item: Some(item), .. }) if from != module || item != name => {
                return match self.follow(from, item, far - 1) {
                    Origin::Missing | Origin::Outside(_) if self.is_module(&format!("{from}.{item}")) => Origin::Module(format!("{from}.{item}")),
                    o => found(o),
                };
            }
            Some(What::Import { module: from, item: None, .. }) => return if self.is_module(from) { Origin::Module(from.clone()) } else { Origin::Outside(from.clone()) },
            Some(What::Variable(Variable { alias: Some(a), .. })) if a != name => {
                return match self.meaning(module, a, far - 1) {
                    o @ Origin::Here(_) if matches!(self.item_of(&o).map(|i| &i.what), Some(What::Function(_) | What::Class(_))) => o,
                    _ => Origin::Here((module.into(), name.into())),
                };
            }
            Some(What::Import { .. }) | None => {}
            Some(_) => return Origin::Here((module.into(), name.into())),
        }
        if self.is_module(&full()) {
            return Origin::Module(full());
        }
        for s in &m.stars {
            match self.modules.get(s) {
                None => return Origin::Outside(full()),
                Some(k) if k.offered.as_ref().map_or(name.starts_with('_'), |all| !all.iter().any(|n| n == name)) => {}
                Some(_) => match self.follow(s, name, far - 1) {
                    Origin::Missing | Origin::Module(_) => {}
                    o => return o,
                },
            }
        }
        if m.gives_any { Origin::Outside(full()) } else { Origin::Missing }
    }

    fn item_of(&self, o: &Origin) -> Option<&Item> {
        if let Origin::Here(key) = o { self.item(key) } else { None }
    }

    /// What `a.b.c` in a module stands for.
    fn meaning(&self, module: &str, path: &str, far: usize) -> Origin {
        let (first, mut rest) = path.split_once('.').unwrap_or((path, ""));
        let mut now = self.follow(module, first, far);
        while !rest.is_empty() {
            let (next, after) = rest.split_once('.').unwrap_or((rest, ""));
            now = match now {
                Origin::Module(m) => self.follow(&m, next, far),
                Origin::Outside(o) => Origin::Outside(format!("{o}.{next}")),
                _ => return Origin::Missing,
            };
            rest = after;
        }
        now
    }

    /// Whether only `__getattr__` of the module may still give it.
    pub fn may_give(&self, (module, name): &Key) -> bool {
        self.modules.get(module).is_some_and(|m| m.gives_any && !m.globals.contains_key(name)) && matches!(self.origin(module, name), Origin::Outside(o) if o == format!("{module}.{name}"))
    }

    /// Whether a public module names it.
    pub fn offered_somewhere(&self, key: &Key) -> bool {
        self.ways.get_or_init(|| self.offered()).contains_key(key)
    }

    fn is_module(&self, name: &str) -> bool {
        self.modules.contains_key(name)
    }

    /// Every way in which others can import something, with what it is.
    pub fn offered(&self) -> BTreeMap<Key, Vec<Key>> {
        let mut out: BTreeMap<Key, Vec<Key>> = BTreeMap::new();
        for (name, m) in self.modules.iter().filter(|(n, _)| is_public_module(n)) {
            for n in self.names(name, m, FAR).into_iter().filter(|n| !n.starts_with("__")) {
                if let Origin::Here(key) = self.origin(name, &n) {
                    out.entry(key).or_default().push((name.clone(), n));
                }
            }
        }
        // The shortest way is the one to tell.
        for ways in out.values_mut() {
            ways.sort_by_key(|(m, n)| (m.matches('.').count(), m.len() + n.len(), m.clone()));
        }
        out
    }

    fn names(&self, module: &str, m: &Module, far: usize) -> BTreeSet<String> {
        if let Some(all) = &m.offered {
            return all.iter().cloned().collect();
        }
        let top = module.split('.').next().unwrap_or("");
        let is_own = |from: &str| from.split('.').next() == Some(top);
        let is_meant = |i: &Item| match &i.what {
            What::Import { module, is_export, .. } => *is_export || m.is_init && is_own(module),
            _ => true,
        };
        let mut out: BTreeSet<String> = m.globals.iter().filter(|(n, i)| !n.starts_with('_') && is_meant(i)).map(|(n, _)| n.clone()).collect();
        if m.is_init && far > 0 {
            for (s, k) in m.stars.iter().filter_map(|s| Some((s, self.modules.get(s)?))) {
                out.extend(self.names(s, k, far - 1));
            }
        }
        out
    }

    pub fn ancestors<'a>(&'a self, key: &Key, class: &'a Class) -> Ancestors<'a> {
        let mut out = Ancestors { ours: vec![], outside: BTreeSet::new() };
        self.climb(key, class, &mut out, FAR);
        // What several inherit from comes after them.
        let mut seen: BTreeSet<Key> = BTreeSet::new();
        out.ours.reverse();
        out.ours.retain(|(k, _)| seen.insert(k.clone()));
        out.ours.reverse();
        out
    }

    fn climb<'a>(&'a self, key: &Key, class: &'a Class, out: &mut Ancestors<'a>, far: usize) {
        out.ours.push((key.clone(), class));
        if far == 0 {
            return;
        }
        for b in &class.bases {
            match self.meaning(&key.0, b, FAR) {
                Origin::Here(k) if &k != key => match self.item(&k).map(|i| &i.what) {
                    Some(What::Class(c)) => self.climb(&k, c, out, far - 1),
                    _ => _ = out.outside.insert(format!("{}.{}", k.0, k.1)),
                },
                Origin::Outside(o) => _ = out.outside.insert(o),
                // Python's own.
                _ => _ = out.outside.insert(b.clone()),
            }
        }
    }

    /// A member of a class, also one that it inherits, and who has it.
    pub fn member<'a>(all: &Ancestors<'a>, name: &str) -> Option<(Key, &'a Item)> {
        for (k, c) in &all.ours {
            let Some(mut i) = c.members.get(name) else { continue };
            if let What::Variable(Variable { alias: Some(a), .. }) = &i.what
                && let Some(other) = c.members.get(a.as_str()).filter(|o| matches!(o.what, What::Function(_)))
            {
                i = other;
            }
            return Some((k.clone(), i));
        }
        None
    }

    /// How a class is called, and where that is said. None if only another package knows.
    pub fn constructor(all: &Ancestors<'_>) -> Option<(Key, Vec<Signature>)> {
        for (n, (k, c)) in all.ours.iter().enumerate() {
            if c.made_of_fields != Fields::None && !c.members.contains_key("__init__") {
                let mut params: Vec<Param> = Vec::new();
                for (_, c) in all.ours[n..].iter().rev() {
                    for f in &c.fields {
                        match params.iter_mut().find(|p| p.name == f.name) {
                            Some(p) => *p = f.clone(),
                            None => params.push(f.clone()),
                        }
                    }
                }
                params.sort_by_key(|p| p.by == By::Keyword);
                return Some((k.clone(), vec![Signature { params, ..Signature::default() }]));
            }
            for name in ["__init__", "__new__"] {
                if let Some(Item { what: What::Function(f), .. }) = c.members.get(name) {
                    let signatures = f.signatures.iter().cloned().map(|s| Signature { returns: None, ..s }).collect();
                    return Some((k.clone(), signatures));
                }
            }
        }
        let is_plain = |o: &String| matches!(last(o), "object" | "Generic" | "Protocol" | "ABC");
        all.outside.iter().all(is_plain).then(|| (all.ours[0].0.clone(), vec![Signature::default()]))
    }
}

pub fn is_public_member(name: &str) -> bool {
    !is_private(name) && !matches!(name, "__init__" | "__new__" | "__slots__" | "__doc__" | "__module__" | "__init_subclass__" | "__repr__" | "__annotations__" | "__qualname__" | "__match_args__" | "__abstractmethods__" | "__post_init__" | "__hash__" | "__del__" | "__weakref__" | "__dict__")
}
