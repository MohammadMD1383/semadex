//! Who uses a method that Python calls by itself: `__enter__` through `with cart:`, `__len__` through
//! `len(cart)`.

use crate::imports::{ProjectFiles, Source, in_each};
use crate::members::{above, below, is_ours};
use crate::signature::{Place, function_at};
use crate::{large, rename, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_expr};
use ruff_python_ast::{self as ast, AnyNodeRef, CmpOp, Expr, ExprContext, Operator, Stmt, UnaryOp};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashSet;
use std::collections::VecDeque;
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::types::certainty;

/// Every place that uses what is at this offset, and what else to know of it.
pub fn references(db: &ProjectDatabase, file: File, at: TextSize, with_declaration: bool) -> (Vec<(File, TextRange)>, Option<String>) {
    let program = db.program_file(file);
    let mut all: Vec<(File, TextRange)> = salsa::attach(db, || ty_ide::find_references(db, program, at, with_declaration)).into_iter().flatten().map(|r| (r.file(), r.range())).collect();
    let Some(method) = method_at(db, file, at) else {
        let note = members(db, file, at, with_declaration, &mut all);
        return (all, note);
    };
    let near = named(db, &method);
    let is_large = near.is_some();
    let files: Vec<File> = db.project_files().filter(|f| near.as_ref().is_none_or(|n| n.contains(f))).collect();
    let is_known = is_seen(&method.name);
    let found = if is_known { in_each(db, files, |db, file| Search::through(db, file, &method)) } else { vec![] };
    let mut unsure: Vec<(File, TextRange)> = Vec::new();
    for f in found {
        all.extend(f.sure);
        unsure.extend(f.unsure);
    }
    // Calls of the class, and of its objects.
    for c in salsa::attach(db, || ty_ide::incoming_calls_among(db, program, at, near.as_ref())) {
        all.extend(c.from_ranges.iter().map(|r| (c.from.file, *r)));
    }
    let mut seen = FxHashSet::default();
    all.retain(|p| seen.insert(*p));
    let name = &method.name;
    let note = match unsure.as_slice() {
        [] if is_known && is_large => Some(only_near(&method)),
        [] if is_known || is_called(name) => None,
        [] => Some(format!("Python calls `{name}` by itself. Only the places that name it are listed.")),
        [(file, r), ..] => {
            let place = text::disk_path(db, *file).map_or("", |p| p.strip_prefix(root(db)).map_or(p.as_str(), |p| p.as_str()));
            let many = unsure.len();
            let them = if many == 1 { "1 more place may call".to_string() } else { format!("{many} more places may call") };
            Some(format!("{them} `{name}`, but the type there is unknown, such as {place}:{}.", text::line(db, *file, r.start())))
        }
    };
    (all, note)
}

/// Adds where a member is named without a dot, as in `replace(x, name=1)`, `t["name"]` and `{"name": 1}`,
/// and where it is reached through a class above.
fn members(db: &ProjectDatabase, file: File, at: TextSize, with_declaration: bool, all: &mut Vec<(File, TextRange)>) -> Option<String> {
    let place = rename::field_at(db, file, at);
    let (file, at) = place.unwrap_or((file, at));
    let references = |file: File, at: TextSize, with: bool| salsa::attach(db, || ty_ide::find_references(db, db.program_file(file), at, with)).into_iter().flatten().map(|r| (r.file(), r.range())).collect::<Vec<_>>();
    if place.is_some() {
        *all = references(file, at, with_declaration);
    }
    let declared = salsa::attach(db, || ty_ide::goto_declaration(db, db.program_file(file), at)).into_iter().flat_map(|t| t.value.into_iter());
    let declared: Vec<_> = declared.map(|t| (t.file(), t.focus_range())).filter(|(_, r)| !r.is_empty()).collect();
    let (file, own) = *declared.first()?;
    let name = source_text(db, file).as_str()[own].to_string();
    all.extend(rename::fields_looked_up(db, &name, &declared));
    if name != "self" && name != "cls" {
        let functions: Vec<_> = declared.iter().filter_map(|(f, r)| Some((*f, rename::function_of(db, *f, *r)?))).collect();
        all.extend(rename::named_in_calls(db, &name, &functions));
    }
    let mut seen = FxHashSet::default();
    all.retain(|p| seen.insert(*p));
    // What sets a property is another function of the same name.
    let source = Source::new(db, file);
    if let Some(class) = function_at(source.body(), own).and_then(|f| f.class) {
        let parts = rename::given_at(db, &Place { file, name: class.name.range() }, &name);
        for r in parts.iter().filter(|r| **r != own) {
            all.extend(references(file, r.start(), false).into_iter().filter(|p| !(p.0 == file && parts.contains(&p.1)) && seen.insert(*p)));
        }
    }
    let mut note = None;
    for (file, at, text) in overridden(db, file, own.start()) {
        let before = all.len();
        all.extend(references(file, at, false).into_iter().filter(|p| seen.insert(*p)));
        if all.len() > before {
            note.get_or_insert(text);
        }
    }
    note
}

/// The same member in the classes of the project above the one that defines it here, the nearest first.
pub fn overridden(db: &ProjectDatabase, file: File, at: TextSize) -> Vec<(File, TextSize, String)> {
    let (s, range) = (Source::new(db, file), TextRange::empty(at));
    let name = source_text(db, file).as_str()[at.to_usize()..].split(|c: char| c != '_' && !c.is_alphanumeric()).next().unwrap_or("").to_string();
    // Python looks for a private name in the same class only.
    if name.starts_with("__") {
        return vec![];
    }
    let Some(class) = rename::owner(&s, &name, TextRange::at(range.start(), text::size(name.len()))) else { return vec![] };
    let title = |c: &Place| format!("{}.{name}", &source_text(db, c.file).as_str()[c.name]);
    let mut found = Vec::new();
    let mut seen = FxHashSet::from_iter([(class.file, class.name)]);
    let mut next = VecDeque::from([class.clone()]);
    while let Some(c) = next.pop_front() {
        for (_, up) in above(db, &c) {
            if !is_ours(db, up.file) || !seen.insert((up.file, up.name)) {
                continue;
            }
            if let Some(r) = rename::given_at(db, &up, &name).first() {
                found.push((up.file, r.start(), format!("some of these go through `{}`, which `{}` overrides", title(&up), title(&class))));
            }
            next.push_back(up);
        }
    }
    found
}

/// The files that name the class or one made from it, where the project is large. Types take more memory
/// than a small machine has, and most code that has such an object names its class.
fn named(db: &ProjectDatabase, method: &Method) -> Option<FxHashSet<File>> {
    if !large::is_large(db.project_files().count()) {
        return None;
    }
    let mut names: FxHashSet<String> = FxHashSet::from_iter([method.class_name.clone()]);
    let mut seen: FxHashSet<(File, TextRange)> = FxHashSet::default();
    let mut next = vec![method.class.clone()];
    while let Some(class) = next.pop() {
        for (name, heir) in below(db, &class) {
            if seen.insert((heir.file, heir.name)) {
                names.insert(name);
                next.push(heir);
            }
        }
    }
    let is_word = |c: char| c == '_' || c.is_alphanumeric();
    let is_near = |f: &File| source_text(db, *f).as_str().split(|c| !is_word(c)).any(|w| names.contains(w));
    Some(db.project_files().filter(is_near).collect())
}

fn only_near(m: &Method) -> String {
    format!("Only files that name `{}` or a class made from it were searched for what calls `{}`: the project is too large to read it all.", m.class_name, m.name)
}

/// The files that may call a special method, and what to say of the others.
pub fn may_call(db: &ProjectDatabase, file: File, at: TextSize) -> (Option<FxHashSet<File>>, Option<String>) {
    let Some(method) = method_at(db, file, at) else { return (None, None) };
    let near = named(db, &method);
    let note = near.is_some().then(|| only_near(&method));
    (near, note)
}

fn root(db: &ProjectDatabase) -> &ruff_db::system::SystemPath {
    use ty_project::Db as _;
    db.project().root(db)
}

struct Method {
    name: String,
    class: Place,
    class_name: String,
}

/// The method with a special name that is defined here.
fn method_at(db: &ProjectDatabase, file: File, at: TextSize) -> Option<Method> {
    let s = Source::new(db, file);
    let f = function_at(s.body(), TextRange::empty(at))?;
    let name = f.function.name.as_str();
    let is_special = name.len() > 4 && name.starts_with("__") && name.ends_with("__");
    let class = f.class.filter(|_| is_special && f.function.name.range().contains_inclusive(at))?;
    Some(Method { name: name.to_string(), class: Place { file, name: class.name.range() }, class_name: class.name.to_string() })
}

/// Whether the calls of ty's call hierarchy are all there is.
fn is_called(name: &str) -> bool {
    matches!(name, "__init__" | "__new__" | "__call__")
}

/// Whether `Search` knows every kind of code that calls it.
fn is_seen(name: &str) -> bool {
    let binary = || name.strip_prefix("__").and_then(|n| n.strip_suffix("__")).is_some_and(|n| OPERATORS.iter().any(|o| n == *o || n.strip_prefix(['r', 'i']) == Some(*o)));
    matches!(
        name,
        "__init__" | "__new__" | "__post_init__" | "__enter__" | "__exit__" | "__aenter__" | "__aexit__" | "__iter__" | "__aiter__" | "__next__" | "__anext__" | "__getitem__" | "__setitem__" | "__delitem__" | "__len__" | "__contains__" | "__bool__" | "__neg__" | "__pos__" | "__invert__" | "__await__" | "__lt__" | "__le__" | "__gt__" | "__ge__" | "__int__" | "__float__" | "__abs__" | "__reversed__" | "__round__"
    ) || binary()
}

const OPERATORS: &[&str] = &["add", "sub", "mul", "matmul", "truediv", "mod", "pow", "lshift", "rshift", "or", "xor", "and", "floordiv"];

fn operator(o: Operator) -> &'static str {
    OPERATORS[match o {
        Operator::Add => 0,
        Operator::Sub => 1,
        Operator::Mult => 2,
        Operator::MatMult => 3,
        Operator::Div => 4,
        Operator::Mod => 5,
        Operator::Pow => 6,
        Operator::LShift => 7,
        Operator::RShift => 8,
        Operator::BitOr => 9,
        Operator::BitXor => 10,
        Operator::BitAnd => 11,
        Operator::FloorDiv => 12,
    }]
}

#[derive(Default)]
struct Found {
    sure: Vec<(File, TextRange)>,
    unsure: Vec<(File, TextRange)>,
}

struct Search<'a, 'db> {
    db: &'a ProjectDatabase,
    s: &'a Source<'db>,
    method: &'a Method,
    found: Found,
}

impl Search<'_, '_> {
    fn through(db: &ProjectDatabase, file: File, method: &Method) -> Found {
        let s = Source::new(db, file);
        let mut search = Search { db, s: &s, method, found: Found::default() };
        salsa::attach(db, || s.body().iter().for_each(|b| search.visit_stmt(b)));
        search.found
    }

    /// The object that `of` gives gets one of these methods called.
    fn calls(&mut self, of: &Expr, names: &[&str]) {
        self.calls_at(of, names, of.range());
    }

    fn calls_at(&mut self, of: &Expr, names: &[&str], at: TextRange) {
        if !names.contains(&self.method.name.as_str()) {
            return;
        }
        let place = (self.s.file, at);
        let Some(types) = certainty::classes(&self.s.model, of) else {
            self.found.unsure.push(place);
            return;
        };
        if types.iter().any(|t| self.is_ours(t)) {
            self.found.sure.push(place);
        }
    }

    /// Whether the method is the first of its name in this order of classes.
    fn is_ours(&self, order: &[(File, &ast::name::Name)]) -> bool {
        let own = &self.method.class;
        let is_own = |(file, name): &(File, &ast::name::Name)| *file == own.file && name.as_str() == self.method.class_name;
        let Some(n) = order.iter().position(is_own) else { return false };
        order[..n].iter().all(|(file, name)| {
            let t = Source::new(self.db, *file);
            let class = class_named(t.body(), name);
            class.is_none_or(|c| !crate::scopes::bound(&c.body).iter().any(|(n, _)| *n == self.method.name))
        })
    }

    fn is_true(&mut self, e: &Expr) {
        match e {
            Expr::BoolOp(b) => b.values.iter().for_each(|v| self.is_true(v)),
            Expr::UnaryOp(u) if u.op == UnaryOp::Not => self.is_true(&u.operand),
            Expr::Compare(_) => {}
            e => self.calls(e, &["__bool__", "__len__"]),
        }
    }

    fn goes_through(&mut self, e: &Expr, is_async: bool) {
        self.calls(e, if is_async { &["__aiter__", "__anext__"] } else { &["__iter__", "__next__"] });
    }
}

fn class_named<'a>(body: &'a [Stmt], name: &str) -> Option<&'a ast::StmtClassDef> {
    struct Finder<'a, 'n>(&'n str, Option<&'a ast::StmtClassDef>);
    impl<'a> SourceOrderVisitor<'a> for Finder<'a, '_> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::StmtClassDef(c) = node
                && c.name.as_str() == self.0
            {
                self.1 = self.1.or(Some(c));
            }
            if self.1.is_some() || node.is_expression() { TraversalSignal::Skip } else { TraversalSignal::Traverse }
        }
    }
    let mut f = Finder(name, None);
    body.iter().for_each(|b| f.visit_stmt(b));
    f.1
}

impl<'a> SourceOrderVisitor<'a> for Search<'_, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtWith(w) => {
                for i in &w.items {
                    self.calls(&i.context_expr, if w.is_async { &["__aenter__", "__aexit__"] } else { &["__enter__", "__exit__"] });
                }
            }
            AnyNodeRef::StmtFor(f) => self.goes_through(&f.iter, f.is_async),
            AnyNodeRef::Comprehension(c) => {
                self.goes_through(&c.iter, c.is_async);
                c.ifs.iter().for_each(|i| self.is_true(i));
            }
            AnyNodeRef::ExprStarred(e) if e.ctx.is_load() => self.goes_through(&e.value, false),
            AnyNodeRef::ExprYieldFrom(y) => self.goes_through(&y.value, false),
            AnyNodeRef::StmtAssign(a) if a.targets.iter().any(|t| t.is_tuple_expr() || t.is_list_expr()) => self.goes_through(&a.value, false),
            AnyNodeRef::ExprAwait(a) => self.calls(&a.value, &["__await__"]),
            AnyNodeRef::ExprSubscript(x) => {
                let name = match x.ctx {
                    ExprContext::Load => "__getitem__",
                    ExprContext::Store => "__setitem__",
                    _ => "__delitem__",
                };
                self.calls_at(&x.value, &[name], x.range());
            }
            AnyNodeRef::ExprBinOp(b) => {
                let name = operator(b.op);
                self.calls_at(&b.left, &[&format!("__{name}__")], b.range());
                self.calls_at(&b.right, &[&format!("__r{name}__")], b.range());
            }
            AnyNodeRef::StmtAugAssign(a) => {
                let name = operator(a.op);
                self.calls_at(&a.target, &[&format!("__i{name}__"), &format!("__{name}__")], a.range());
                self.calls_at(&a.value, &[&format!("__r{name}__")], a.range());
                if let Expr::Subscript(x) = &*a.target {
                    self.calls_at(&x.value, &["__getitem__"], x.range());
                }
            }
            AnyNodeRef::ExprUnaryOp(u) => match u.op {
                UnaryOp::USub => self.calls_at(&u.operand, &["__neg__"], u.range()),
                UnaryOp::UAdd => self.calls_at(&u.operand, &["__pos__"], u.range()),
                UnaryOp::Invert => self.calls_at(&u.operand, &["__invert__"], u.range()),
                UnaryOp::Not => self.is_true(&u.operand),
            },
            AnyNodeRef::ExprCompare(c) => {
                for ((left, right), op) in c.operands.iter().zip(c.operands.iter().skip(1)).zip(&c.ops) {
                    let at = TextRange::new(left.start(), right.end());
                    let (own, other) = match op {
                        CmpOp::Lt => ("__lt__", "__gt__"),
                        CmpOp::LtE => ("__le__", "__ge__"),
                        CmpOp::Gt => ("__gt__", "__lt__"),
                        CmpOp::GtE => ("__ge__", "__le__"),
                        CmpOp::In | CmpOp::NotIn => {
                            self.calls_at(right, &["__contains__"], at);
                            continue;
                        }
                        _ => continue,
                    };
                    self.calls_at(left, &[own], at);
                    self.calls_at(right, &[other], at);
                }
            }
            AnyNodeRef::StmtIf(i) => self.is_true(&i.test),
            AnyNodeRef::ElifElseClause(c) => c.test.iter().for_each(|t| self.is_true(t)),
            AnyNodeRef::StmtWhile(w) => self.is_true(&w.test),
            AnyNodeRef::StmtAssert(a) => self.is_true(&a.test),
            AnyNodeRef::ExprIf(i) => self.is_true(&i.test),
            AnyNodeRef::ExprBoolOp(b) => b.values.iter().rev().skip(1).for_each(|v| self.is_true(v)),
            _ => {}
        }
        TraversalSignal::Traverse
    }

    fn visit_expr(&mut self, e: &'a Expr) {
        if let Expr::Call(c) = e {
            self.call(e, c);
        }
        walk_expr(self, e);
    }
}

impl Search<'_, '_> {
    fn call(&mut self, made: &Expr, c: &ast::ExprCall) {
        // An unknown function is most often no class.
        if certainty::is_class(&self.s.model, &c.func) {
            let name = if let Expr::Attribute(a) = &*c.func { a.attr.range() } else { c.func.range() };
            self.calls_at(made, &["__init__", "__new__", "__post_init__"], name);
        }
        let (Expr::Name(f), Some(first)) = (&*c.func, c.arguments.args.first()) else { return };
        let names: &[&str] = match f.id.as_str() {
            "len" => &["__len__"],
            "bool" => &["__bool__", "__len__"],
            "iter" | "list" | "tuple" | "set" | "frozenset" | "sorted" | "sum" | "any" | "all" | "enumerate" | "dict" => &["__iter__"],
            "min" | "max" if c.arguments.args.len() == 1 => &["__iter__"],
            "aiter" => &["__aiter__"],
            "next" => &["__next__"],
            "anext" => &["__anext__"],
            "int" => &["__int__"],
            "float" => &["__float__"],
            "abs" => &["__abs__"],
            "round" => &["__round__"],
            "reversed" => &["__reversed__", "__len__", "__getitem__"],
            "zip" => {
                c.arguments.args.iter().for_each(|a| self.calls(a, &["__iter__"]));
                return;
            }
            "map" | "filter" => {
                c.arguments.args.iter().skip(1).for_each(|a| self.calls(a, &["__iter__"]));
                return;
            }
            _ => return,
        };
        self.calls(first, names);
    }
}
