//! Findings about the kind of a value that are certain, because the value is written right there or
//! comes from a call whose result can't be anything else: `1()`, `fetch()["a"]` where `fetch` is an
//! `async def`, `for x in Cart()`.

use ruff_db::diagnostic::Diagnostic;
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body, walk_expr};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Operator, Stmt};
use ruff_text_size::{Ranged, TextRange};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::certainty::{self, Gives};

use crate::certain;

/// How many calls and variables to follow.
const STEPS: usize = 4;

/// Whether what ty says of a value fails in Python every time.
pub fn fails(db: &ProjectDatabase, file: File, range: TextRange, d: &Diagnostic) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let v = Value { db, model: &SemanticModel::new(db, program), module: parsed.syntax() };
    let above = certain::ancestors(parsed.syntax().into(), range);
    let mut words = d.headline_message().to_string() + &d.concise_message().to_str();
    d.sub_diagnostics().iter().for_each(|s| words += &s.concise_message().to_str());
    // Of several things that a name can stand for, others may fit.
    if words.contains("Union variant") || words.contains("in union") {
        return false;
    }
    // The outermost expression that is exactly there.
    let whole = above.iter().rev().filter(|n| n.range() == range).find_map(|n| n.as_expr_ref());
    let is_exact = |e: &Expr| v.is_exact(e, STEPS);
    // It can also be about what is in it: `for (a, b), c in enumerate(all)`.
    let is_itself = |e: &Expr| is_exact(e) && v.is_called_so(e, &words) && !["__iter__", "__await__"].iter().any(|m| words.contains(m) && certainty::has_member(v.model, e, m));
    match d.id().as_str() {
        // The forgotten `await`.
        "missing-attribute" => above.iter().any(|n| match n {
            AnyNodeRef::ExprAttribute(a) => a.range().contains_range(range) && v.is_later(&a.value) && v.is_called_so(&a.value, &words),
            _ => false,
        }),
        "not-callable" => above.iter().any(|n| matches!(n, AnyNodeRef::ExprCall(c) if (c.range() == range || c.func.range() == range) && is_exact(&c.func))),
        "not-subscriptable" => above.iter().any(|n| match n {
            AnyNodeRef::ExprSubscript(s) if s.range() == range || s.value.range() == range => is_exact(&s.value) && !v.is_class_of_a_library(&s.value),
            _ => false,
        }),
        "not-iterable" | "invalid-await" | "invalid-context-manager" if !words.contains("may not") && !words.contains("does not correctly") => above.iter().any(|n| match n {
            AnyNodeRef::StmtFor(f) => f.iter.range() == range && is_itself(&f.iter),
            AnyNodeRef::StmtAssign(a) => a.value.range() == range && a.targets.iter().any(|t| t.is_tuple_expr() || t.is_list_expr()) && is_itself(&a.value),
            AnyNodeRef::Comprehension(c) => c.iter.range() == range && is_itself(&c.iter),
            AnyNodeRef::WithItem(w) => w.context_expr.range() == range && is_itself(&w.context_expr),
            AnyNodeRef::ExprAwait(a) => (a.value.range() == range || a.range() == range) && is_itself(&a.value),
            AnyNodeRef::ExprStarred(s) => (s.value.range() == range || s.range() == range) && is_itself(&s.value),
            AnyNodeRef::ExprYieldFrom(y) => (y.value.range() == range || y.range() == range) && is_itself(&y.value),
            _ => false,
        }),
        "invalid-raise" => above.iter().any(|n| match n {
            AnyNodeRef::StmtRaise(r) => [&r.exc, &r.cause].into_iter().flatten().any(|e| e.range() == range && (is_exact(e) || matches!(&**e, Expr::Name(n) if n.id == "NotImplemented"))),
            _ => false,
        }),
        "invalid-base" => whole.is_some() && above.iter().any(|n| matches!(n, AnyNodeRef::StmtClassDef(c) if c.bases().iter().any(|b| b.range() == range && (b.is_literal_expr() || certainty::is_display(b))))),
        "index-out-of-bounds" => above.iter().any(|n| matches!(n, AnyNodeRef::ExprSubscript(s) if is_exact(&s.value))),
        // Without `@final` that someone wrote, it is one that Python itself keeps from having subclasses:
        // `bool`, or an enum with members.
        "subclass-of-final-class" => above.iter().any(|n| matches!(n, AnyNodeRef::StmtClassDef(c) if c.bases().iter().any(|b| b.range() == range && v.is_final(b)))),
        "unavailable-implicit-super-arguments" => true,
        "unsupported-operator" => above.iter().any(|n| v.is_impossible(n, range)),
        "invalid-assignment" => above.iter().any(|n| v.cant_be_set(n, range, &words)),
        "invalid-argument-type" if is_surely_of(&v, above.as_slice(), range) => above.iter().any(|n| matches!(n, AnyNodeRef::ExprCall(c) if v.is_wrong_argument(c, range, &words))),
        "no-matching-overload" => above.iter().any(|n| matches!(n, AnyNodeRef::ExprCall(c) if (c.range() == range || c.func.range() == range) && v.fits_nothing(c))),
        "missing-argument" | "too-many-positional-arguments" => above.iter().any(|n| matches!(n, AnyNodeRef::ExprCall(c) if c.func.is_lambda_expr() && c.range().contains_range(range) && !has_star(c))),
        _ => false,
    }
}

/// The call with the forgotten `await` that a finding is about, and what to put in its place, where
/// the function around it is an `async def`.
pub fn forgotten_await(db: &ProjectDatabase, file: File, d: &Diagnostic) -> Option<(TextRange, Option<String>)> {
    let says_so = |text: &str| text.contains("CoroutineType");
    if !says_so(d.headline_message()) && !says_so(&d.concise_message().to_str()) && !d.sub_diagnostics().iter().any(|s| says_so(&s.concise_message().to_str())) && !d.primary_annotation().and_then(|a| a.get_message()).is_some_and(says_so) {
        return None;
    }
    let range = d.range()?;
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let v = Value { db, model: &SemanticModel::new(db, program), module: parsed.syntax() };
    let above = certain::ancestors(parsed.syntax().into(), range);
    let is_it = |e: &Expr| v.class(e) == Some("CoroutineType") && v.is_later(e);
    let call = above.iter().find_map(|n| match n {
        AnyNodeRef::ExprAttribute(a) if is_it(&a.value) => Some(&*a.value),
        AnyNodeRef::ExprSubscript(s) if is_it(&s.value) => Some(&*s.value),
        AnyNodeRef::ExprBinOp(b) => [&*b.left, &*b.right].into_iter().find(|e| is_it(e)),
        AnyNodeRef::ExprCompare(c) => c.operands.iter().find(|e| is_it(e)),
        AnyNodeRef::StmtAugAssign(a) if is_it(&a.value) => Some(&*a.value),
        AnyNodeRef::ExprUnaryOp(u) if is_it(&u.operand) => Some(&*u.operand),
        AnyNodeRef::ExprCall(c) => c.arguments.args.iter().chain(c.arguments.keywords.iter().map(|k| &k.value)).chain([&*c.func]).find(|e| is_it(e) && (e.range().contains_range(range) || range.contains_range(e.range()))),
        AnyNodeRef::StmtFor(f) if f.iter.range() == range && is_it(&f.iter) => Some(&*f.iter),
        AnyNodeRef::Comprehension(c) if c.iter.range() == range && is_it(&c.iter) => Some(&c.iter),
        AnyNodeRef::WithItem(w) if is_it(&w.context_expr) => Some(&w.context_expr),
        AnyNodeRef::StmtAssign(a) if is_it(&a.value) => Some(&*a.value),
        AnyNodeRef::StmtIf(i) if is_it(&i.test) => Some(&*i.test),
        AnyNodeRef::ElifElseClause(c) => c.test.as_ref().filter(|t| is_it(t)),
        AnyNodeRef::StmtWhile(w) if is_it(&w.test) => Some(&*w.test),
        AnyNodeRef::ExprIf(i) if is_it(&i.test) => Some(&*i.test),
        AnyNodeRef::ExprBoolOp(b) => b.values.iter().find(|e| is_it(e) && e.range().contains_range(range)),
        _ => None,
    })?;
    let needs_parens = above.iter().any(|n| match n {
        AnyNodeRef::ExprAttribute(a) => a.value.range() == call.range(),
        AnyNodeRef::ExprSubscript(s) => s.value.range() == call.range(),
        AnyNodeRef::ExprCall(c) => c.func.range() == call.range(),
        _ => false,
    });
    let within = above.iter().find(|n| matches!(n, AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::ExprLambda(_) | AnyNodeRef::StmtClassDef(_)));
    let can_wait = matches!(within, Some(AnyNodeRef::StmtFunctionDef(f)) if f.is_async && f.body.iter().any(|s| s.range().contains_range(range)));
    let source = ruff_db::source::source_text(db, file);
    let text = &source.as_str()[call.range()];
    Some((call.range(), can_wait.then(|| if needs_parens { format!("(await {text})") } else { format!("await {text}") })))
}

/// Findings of Ruff about code that raises an exception each time it runs.
pub const FAILS_FOR_RUFF: &[&str] = &[
    "F501", "F502", "F503", "F505", "F506", "F507", "F508", "F509", "F521", "F524", "F525", "F633", "PLE0237", "PLE0643", "PLE1300", "PLE1307", "PLE1507", "PLW1501", "RUF016",
];

/// Whether the function that gets the argument is certain too: `x.split("a")`, where `x` is `bytes`
/// as far as ty knows, can be about a text.
fn is_surely_of(v: &Value, above: &[AnyNodeRef], range: TextRange) -> bool {
    above.iter().any(|n| match n {
        AnyNodeRef::ExprCall(c) if c.arguments.range().contains_range(range) => match &*c.func {
            Expr::Attribute(a) => certainty::module(v.model, &a.value).is_some() || v.is_exact(&a.value, STEPS),
            _ => true,
        },
        _ => false,
    })
}

/// Whether the function's name is given something else further on: `fetch = coroutine(fetch)`. ty
/// takes it for the function all the same.
pub fn is_wrapped(db: &ProjectDatabase, model: &SemanticModel<'_>, func: &Expr) -> bool {
    let Some((file, name, _)) = certainty::definition(model, func) else { return false };
    let source = ruff_db::source::source_text(db, file);
    let name = &source.as_str()[name];
    source.as_str().lines().any(|l| l.trim_start().strip_prefix(name).is_some_and(|rest| rest.trim_start().strip_prefix('=').is_some_and(|r| !r.starts_with('='))))
}

fn has_star(call: &ast::ExprCall) -> bool {
    call.arguments.args.iter().any(Expr::is_starred_expr) || call.arguments.keywords.iter().any(|k| k.arg.is_none())
}

struct Value<'a> {
    db: &'a ProjectDatabase,
    model: &'a SemanticModel<'a>,
    module: &'a ast::ModModule,
}

/// Classes whose objects hold others: what they can be compared with and joined to depends on what
/// is in them.
fn is_container(class: &str) -> bool {
    matches!(class, "list" | "dict" | "set" | "frozenset" | "tuple" | "defaultdict" | "OrderedDict" | "Counter" | "deque" | "ChainMap" | "dict_keys" | "dict_items" | "dict_values" | "map" | "filter" | "zip")
}

/// Values without parts, which no function takes for something else.
fn is_plain(class: &str) -> bool {
    matches!(class, "int" | "float" | "complex" | "bool" | "NoneType" | "str" | "bytes")
}

impl<'a> Value<'a> {
    fn class(&self, e: &Expr) -> Option<&str> {
        certainty::class_of_object(self.model, e).map(Name::as_str)
    }

    fn is_class_of_a_library(&self, e: &Expr) -> bool {
        certainty::is_class(self.model, e) && certainty::definition(self.model, e).is_none_or(|(f, ..)| f.is_stub(self.db))
    }

    /// Whether the words are about this value, by the name of its type: "Object of type `list[int]` …".
    fn is_called_so(&self, e: &Expr, words: &str) -> bool {
        let Some(called) = words.split('`').nth(1) else { return false };
        match self.class(e) {
            Some("NoneType") => called == "None",
            Some(class) => called.starts_with("Literal[") && is_plain(class) || called.strip_prefix(class).is_some_and(|rest| rest.is_empty() || rest.starts_with('[')),
            None => ["def ", "<module", "<class", "("].iter().any(|start| called.starts_with(start)),
        }
    }

    fn is_final(&self, base: &Expr) -> bool {
        let Some((file, name, _)) = certainty::definition(self.model, base) else { return false };
        if file.is_stub(self.db) {
            return file.path(self.db).as_str().ends_with("/builtins.pyi");
        }
        let parsed = parsed_module(self.db, self.db.program_file(file).python_file(self.db)).load(self.db);
        certain::ancestors(parsed.syntax().into(), name).iter().any(|n| matches!(n, AnyNodeRef::StmtClassDef(c) if c.name.range() == name && c.decorator_list.is_empty()))
    }

    /// Whether the value is of the class that ty says and of no other, whoever calls this code.
    fn is_exact(&self, e: &Expr, steps: usize) -> bool {
        let Some(steps) = steps.checked_sub(1) else { return false };
        match e {
            Expr::Lambda(_) | Expr::Generator(_) => true,
            _ if e.is_literal_expr() || certainty::is_display(e) => true,
            Expr::UnaryOp(u) => self.is_exact(&u.operand, steps) && self.class(e).is_some(),
            Expr::BinOp(b) => self.is_exact(&b.left, steps) && self.is_exact(&b.right, steps) && self.class(e).is_some(),
            Expr::Call(c) => self.gives_exactly(e, c, steps),
            Expr::Named(n) => self.is_exact(&n.value, steps),
            Expr::Name(n) => certainty::is_named_thing(self.model, e) || self.only_value(n).is_some_and(|value| {
                let is_same = || self.class(value).is_some() && self.class(value) == self.class(e);
                (is_same() || certainty::is_named_thing(self.model, value)) && self.is_exact(value, steps)
            }),
            Expr::Attribute(_) => certainty::is_named_thing(self.model, e),
            _ => false,
        }
    }

    /// Whether this is the coroutine or generator that a call has just made.
    fn is_later(&self, e: &Expr) -> bool {
        matches!(e, Expr::Call(c) if matches!(certainty::gives(self.model, c), Some(Gives::Later))) && self.is_exact(e, STEPS)
    }

    fn gives_exactly(&self, whole: &Expr, c: &ast::ExprCall, steps: usize) -> bool {
        let Some(gives) = certainty::gives(self.model, c) else { return false };
        // A method can be another one in a subclass.
        let is_fixed = || !is_wrapped(self.db, self.model, &c.func) && match &*c.func {
            Expr::Attribute(a) => certainty::module(self.model, &a.value).is_some() || self.is_exact(&a.value, steps) || !certain::is_defined_again(self.db, a.attr.as_str()),
            _ => true,
        };
        match gives {
            Gives::Object => !matches!(&*c.func, Expr::Name(n) if matches!(n.id.as_str(), "type" | "super" | "object" | "property")),
            Gives::Later => is_fixed(),
            Gives::Returned(file, name) => is_fixed() && self.returns_exactly(file, name, self.class(whole), steps),
            Gives::Standard => match &*c.func {
                Expr::Name(n) => certainty::is_builtin(self.model, &c.func) && matches!(n.id.as_str(),
                    "len" | "repr" | "sorted" | "ord" | "chr" | "hash" | "id" | "input" | "ascii" | "bin" | "hex" | "oct" | "print" | "dir" | "isinstance" | "issubclass" | "callable"
                        | "hasattr" | "setattr" | "delattr" | "any" | "all"),
                // The methods of a text give what the stubs say, and those that change a list give nothing.
                Expr::Attribute(a) => match self.class(&a.value) {
                    Some("str" | "bytes") => self.is_exact(&a.value, steps),
                    Some("list" | "dict" | "set") => self.is_exact(&a.value, steps)
                        && matches!(a.attr.as_str(), "append" | "extend" | "sort" | "reverse" | "insert" | "remove" | "clear" | "update" | "add" | "discard" | "copy" | "index" | "count" | "keys" | "values" | "items"),
                    _ => false,
                },
                _ => false,
            },
        }
    }

    /// Whether every `return` of a function without decorators gives such a value, or there is none.
    fn returns_exactly(&self, file: File, name: TextRange, class: Option<&str>, steps: usize) -> bool {
        let program = self.db.program_file(file);
        let parsed = parsed_module(self.db, program.python_file(self.db)).load(self.db);
        let above = certain::ancestors(parsed.syntax().into(), name);
        let Some(f) = above.iter().find_map(|n| if let AnyNodeRef::StmtFunctionDef(f) = n { Some(*f) } else { None }) else { return false };
        // An empty one, or one that only says that it isn't there yet, is for others to fill.
        let is_empty = f.body.iter().all(|s| match s {
            Stmt::Pass(_) | Stmt::Raise(_) => true,
            Stmt::Expr(e) => e.value.is_string_literal_expr() || e.value.is_ellipsis_literal_expr(),
            _ => false,
        });
        if f.name.range() != name || !f.decorator_list.is_empty() || is_empty {
            return false;
        }
        let mut found = Returned::default();
        walk_body(&mut found, &f.body);
        let there = Value { db: self.db, model: &SemanticModel::new(self.db, program), module: parsed.syntax() };
        // The end without a `return` gives `None`, which ty then says too.
        !found.is_open && class.is_some() && found.values.iter().all(|v| there.is_exact(v, steps) && there.class(v) == class) && (!found.values.is_empty() || class == Some("NoneType"))
    }

    /// What a variable gets, if nothing in its function gives it another value.
    fn only_value(&self, n: &ast::ExprName) -> Option<&'a Expr> {
        let above = certain::ancestors(self.module.into(), n.range());
        let scope = above.iter().find_map(|n| match n {
            AnyNodeRef::StmtFunctionDef(f) => Some(Some(*f)),
            AnyNodeRef::StmtClassDef(_) | AnyNodeRef::ExprLambda(_) => Some(None),
            _ => None,
        });
        let mut found = Bound { name: &n.id, values: Vec::<&'a Expr>::new(), others: 0 };
        match scope {
            Some(Some(f)) => {
                // Its value may come from around the function.
                if f.parameters.iter().any(|p| p.name().id == n.id) {
                    return None;
                }
                walk_body(&mut found, &f.body);
            }
            Some(None) => return None,
            None => walk_body(&mut found, &self.module.body),
        }
        match found.values.as_slice() {
            [value] if found.others == 0 && value.end() <= n.start() => Some(*value),
            _ => None,
        }
    }

    /// Whether Python has no such operation for two values that are certain.
    fn is_impossible(&self, n: &AnyNodeRef, range: TextRange) -> bool {
        let can_be_told = |left: &Expr, right: &Expr, is_sum: bool| {
            if !self.is_exact(left, STEPS) || !self.is_exact(right, STEPS) {
                return false;
            }
            let hold = |e: &Expr| self.class(e).is_some_and(is_container);
            !(hold(left) && hold(right)) || is_sum && self.class(left) != self.class(right)
        };
        match n {
            AnyNodeRef::ExprBinOp(b) if b.range() == range => can_be_told(&b.left, &b.right, b.op == Operator::Add),
            AnyNodeRef::ExprUnaryOp(u) if u.range() == range => self.is_exact(&u.operand, STEPS),
            AnyNodeRef::ExprCompare(c) => c.operands.windows(2).any(|pair| {
                let (left, right) = (&pair[0], &pair[1]);
                TextRange::new(left.start(), right.end()) == range && can_be_told(left, right, false)
            }),
            _ => false,
        }
    }

    fn cant_be_set(&self, n: &AnyNodeRef, range: TextRange, words: &str) -> bool {
        let targets = match n {
            AnyNodeRef::StmtAssign(a) => a.targets.as_slice(),
            AnyNodeRef::StmtAugAssign(a) => std::slice::from_ref(&*a.target),
            _ => return false,
        };
        let is_it = |t: &&Expr| t.range() == range || t.is_subscript_expr() && t.start() == range.start();
        let Some(target) = targets.iter().find(is_it) else { return false };
        match (target, n) {
            (Expr::Tuple(_) | Expr::List(_), AnyNodeRef::StmtAssign(a)) => {
                let is_whole = |parts: &[Expr]| !parts.iter().any(Expr::is_starred_expr);
                words.contains("to unpack") && match &*a.value {
                    Expr::Tuple(t) => is_whole(&t.elts),
                    Expr::List(l) => is_whole(&l.elts),
                    _ => false,
                }
            }
            // `os.environ["PORT"] = 8000`.
            (Expr::Subscript(s), AnyNodeRef::StmtAssign(a)) if self.class(&s.value) == Some("_Environ") => self.is_exact(&a.value, STEPS) && self.class(&a.value).is_some_and(|c| c != "str"),
            (Expr::Subscript(s), _) => words.contains("Cannot assign to a subscript") && self.is_exact(&s.value, STEPS)
                && self.class(&s.value).is_some_and(|c| is_plain(c) || matches!(c, "tuple" | "range" | "frozenset" | "GeneratorType" | "CoroutineType")),
            (Expr::Attribute(a), _) => (words.contains("read-only property") || words.contains("is read-only")) && self.is_exact(&a.value, STEPS),
            _ => false,
        }
    }

    /// Whether a function of `builtins` gets something that it can't take, such as `len(1)`.
    fn is_wrong_argument(&self, c: &ast::ExprCall, range: TextRange, words: &str) -> bool {
        // Of `**options`, ty joins the types of all values.
        let keyword = c.arguments.keywords.iter().filter(|k| k.arg.is_some()).find(|k| k.range() == range || k.value.range() == range);
        let Some(value) = c.arguments.args.iter().find(|a| a.range() == range).or(keyword.map(|k| &k.value)) else { return false };
        // These look at it later or not at all.
        let is_lazy = matches!(&*c.func, Expr::Name(n) if matches!(n.id.as_str(), "property" | "staticmethod" | "classmethod" | "map" | "filter" | "slice" | "super" | "type" | "print" | "BaseException" | "Exception") && keyword.is_none());
        if is_lazy || !self.is_builtin(&c.func) || !self.is_exact(value, STEPS) {
            return false;
        }
        let wanted = words.split("Expected `").nth(1).and_then(|w| w.split('`').next()).unwrap_or("");
        // What a list takes depends on what ty thinks is in it.
        let is_method = words.split("bound method `").nth(1).and_then(|w| w.split('.').next());
        if is_method.is_some_and(|class| !matches!(class, "str" | "bytes" | "Random" | "date" | "datetime" | "timedelta")) || matches!(&*c.func, Expr::Name(n) if n.id.starts_with("isinst") || n.id.starts_with("issub")) && self.class(value).is_some_and(is_container) {
            return false;
        }
        // Python also goes through what has only `__getitem__`, and an annotation of `__iter__` that says
        // something else doesn't matter to it.
        let ways = [("Iterable", "__iter__"), ("Iterable", "__getitem__"), ("Sized", "__len__"), ("SupportsNext", "__next__"), ("SupportsAbs", "__abs__"), ("SupportsIndex", "__index__"), ("Supports", "__int__"), ("Supports", "__float__"), ("Reversible", "__reversed__")];
        if ways.iter().any(|(protocol, method)| wanted.contains(protocol) && !self.class(value).is_some_and(is_plain) && certainty::has_member(self.model, value, method)) {
            return false;
        }
        // `print(flush=1)`: anything is true or false.
        if wanted.is_empty() || ["Unknown", "Any", "object"].contains(&wanted) || ["bool", "Literal["].iter().any(|w| wanted.contains(w)) {
            return false;
        }
        match self.class(value) {
            // `"a".startswith(["a", "b"])` takes a tuple only.
            Some("list") if matches!(&*c.func, Expr::Attribute(a) if matches!(a.attr.as_str(), "startswith" | "endswith")) => true,
            // What is in it may be what doesn't fit, and Python may never look at that.
            Some(class) if is_container(class) => !["Iter", "Sequence", "Collection", "Container", "Mapping", "Sized", "list", "tuple", "dict", "set", "Set", "Reversible", "SupportsKeys"].iter().any(|w| wanted.contains(w)),
            Some(_) => true,
            None => certainty::is_named_thing(self.model, value) && !certainty::is_class(self.model, value) && !wanted.contains("->"),
        }
    }

    /// Whether one value is given to a function that needs something to go through, as in `sum(1)`, or
    /// `",".join` gets numbers.
    fn fits_nothing(&self, c: &ast::ExprCall) -> bool {
        let ([only], []) = (&*c.arguments.args, &*c.arguments.keywords) else { return false };
        if !self.is_builtin(&c.func) {
            return false;
        }
        match &*c.func {
            Expr::Name(n) => matches!(n.id.as_str(), "iter" | "dict" | "sum" | "reversed" | "max" | "min" | "sorted" | "list" | "set" | "frozenset" | "tuple")
                && self.is_exact(only, STEPS) && self.class(only).is_some_and(|c| matches!(c, "int" | "float" | "bool" | "NoneType" | "CoroutineType" | "AsyncGeneratorType")),
            Expr::Attribute(a) if a.attr.as_str() == "join" => match only {
                Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. }) => elts.iter().any(|e| self.is_exact(e, STEPS) && self.class(e).is_some_and(|c| is_plain(c) && c != "str" && c != "bytes")),
                _ => self.is_exact(only, STEPS) && self.class(only).is_some_and(|c| matches!(c, "int" | "float" | "bool" | "NoneType" | "CoroutineType" | "AsyncGeneratorType")),
            },
            _ => false,
        }
    }

    /// ty has types of their own for some methods of a text that is written there.
    fn is_builtin(&self, func: &Expr) -> bool {
        certainty::is_builtin(self.model, func) || matches!(func, Expr::Attribute(a) if a.value.is_string_literal_expr())
    }
}

#[derive(Default)]
struct Returned<'a> {
    values: Vec<&'a Expr>,
    /// Whether it also returns without a value, or yields.
    is_open: bool,
}

impl<'a> SourceOrderVisitor<'a> for Returned<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) | AnyNodeRef::ExprLambda(_) => return TraversalSignal::Skip,
            AnyNodeRef::StmtReturn(r) => match &r.value {
                Some(v) => self.values.push(v),
                None => self.is_open = true,
            },
            AnyNodeRef::ExprYield(_) | AnyNodeRef::ExprYieldFrom(_) => self.is_open = true,
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

/// Everything that gives a name a value, here and in the functions inside.
struct Bound<'n, 'a> {
    name: &'n Name,
    values: Vec<&'a Expr>,
    others: usize,
}

impl<'a> SourceOrderVisitor<'a> for Bound<'_, 'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        let is_it = |id: &ast::Identifier| id.id == *self.name;
        let is_target = |t: &Expr| matches!(t, Expr::Name(n) if n.id == *self.name);
        match node {
            AnyNodeRef::StmtAssign(a) if matches!(a.targets.as_slice(), [t] if is_target(t)) => {
                self.values.push(&a.value);
                walk_expr(self, &a.value);
                return TraversalSignal::Skip;
            }
            AnyNodeRef::ExprName(n) if n.id == *self.name && !n.ctx.is_load() => self.others += 1,
            AnyNodeRef::Parameter(p) if is_it(&p.name) => self.others += 1,
            AnyNodeRef::StmtFunctionDef(f) if is_it(&f.name) => self.others += 1,
            AnyNodeRef::StmtClassDef(c) if is_it(&c.name) => self.others += 1,
            AnyNodeRef::StmtGlobal(g) if g.names.iter().any(is_it) => self.others += 1,
            AnyNodeRef::StmtNonlocal(g) if g.names.iter().any(is_it) => self.others += 1,
            AnyNodeRef::Alias(a) if a.asname.as_ref().map_or_else(|| a.name.split('.').next() == Some(self.name.as_str()), is_it) => self.others += 1,
            AnyNodeRef::ExceptHandlerExceptHandler(h) if h.name.as_ref().is_some_and(is_it) => self.others += 1,
            AnyNodeRef::PatternMatchAs(p) if p.name.as_ref().is_some_and(is_it) => self.others += 1,
            AnyNodeRef::PatternMatchStar(p) if p.name.as_ref().is_some_and(is_it) => self.others += 1,
            AnyNodeRef::PatternMatchMapping(p) if p.rest().is_some_and(is_it) => self.others += 1,
            _ => {}
        }
        TraversalSignal::Traverse
    }
}
