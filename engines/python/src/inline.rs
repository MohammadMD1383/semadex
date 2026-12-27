//! Puts the value of a variable, or the code of a function, where its name is used.

use crate::actions::Offer;
use crate::extract::{self, Selected, around, does, indent_of, list_of};
use crate::imports::{Edits, ProjectFiles as _, Source};
use crate::moving::{self, Change, is_init, module_at};
use crate::signature::{self, decorators, function_at};
use crate::{cycles, imports, relocate, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::token::parenthesized_range;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, ExprRef, Stmt};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::{FxHashMap, FxHashSet};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::types::certainty;

pub const VARIABLE: &str = "inline variable";
pub const FUNCTION: &str = "inline function";

/// The variable whose name is selected: its function (None for the module), the statement that sets it, and its value.
struct Variable<'a> {
    name: String,
    function: Option<&'a ast::StmtFunctionDef>,
    statement: &'a Stmt,
    value: &'a Expr,
}

fn variable_at<'a>(s: &'a Source, range: TextRange) -> Option<Result<Variable<'a>, String>> {
    let node = covering_node(s.parsed.syntax().into(), range);
    let AnyNodeRef::ExprName(n) = node.node() else { return None };
    let name = n.id.to_string();
    let a = around(s, n.range())?;
    if a.inner.contains(&name) {
        return None;
    }
    let function = a.functions.iter().copied().find(|f| extract::variables(&[*f]).contains(&name));
    if function.is_none() && a.is_in_class_body {
        return None;
    }
    let body: &[Stmt] = function.map_or(s.body(), |f| &f.body);
    let all: Vec<TextRange> = scopes::bound(body).into_iter().filter(|(b, _)| *b == name).map(|(_, r)| r).collect();
    let first = *all.first()?;
    let statement = extract::innermost(body, first)?;
    let value = match statement {
        Stmt::Assign(a) if matches!(a.targets.as_slice(), [Expr::Name(n)] if n.range() == first) => &*a.value,
        Stmt::AnnAssign(a) if a.target.range() == first => a.value.as_deref()?,
        _ => return None,
    };
    if function.is_some_and(|f| f.parameters.iter().any(|p| p.name().as_str() == name)) || all.len() > 1 {
        let at = all.get(1).unwrap_or(&first);
        return Some(Err(format!("{}: `{name}` gets another value there", s.place(at.start()))));
    }
    if scopes::declared_outside(body).iter().any(|(n, _)| *n == name) {
        return Some(Err(format!("`{name}` is set from other functions too")));
    }
    Some(Ok(Variable { name, function, statement, value }))
}

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    if text::disk_path(db, file).is_none_or(|p| !text::is_code(p)) {
        return vec![];
    }
    let s = Source::new(db, file);
    let mut out = Vec::new();
    if let Some(v) = variable_at(&s, range) {
        let refused = v.and_then(|v| inlined(db, &s, &v)).err();
        out.push(Offer { what: VARIABLE, title: "Inline the variable".into(), kind: "refactor.inline.variable", new_name: None, refused });
    }
    if let Some(f) = function_at(s.body(), signature::chosen(&s, range))
        && let Ok(body) = Code::of(&s, f.function)
    {
        let name = &f.function.name;
        let title = match body.value {
            Some(_) if body.statements.is_empty() => format!("Inline `{name}`: put its value in place of every call, and delete it"),
            _ => format!("Inline `{name}`: put its code in place of every call, and delete it"),
        };
        out.push(Offer { what: FUNCTION, title, kind: "refactor.inline.function", new_name: None, refused: None });
    }
    out
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, what: &str) -> Result<Change, String> {
    let s = Source::new(db, file);
    if what == VARIABLE {
        let v = variable_at(&s, range).ok_or("no variable is selected")??;
        return inlined(db, &s, &v);
    }
    function(db, &s, range)
}

fn makes_object(e: &Expr) -> bool {
    matches!(e, Expr::List(_) | Expr::Dict(_) | Expr::Set(_) | Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) | Expr::Lambda(_))
}

fn reads_objects(e: &Expr) -> bool {
    struct Finder(bool);
    impl<'a> SourceOrderVisitor<'a> for Finder {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            self.0 |= matches!(node, AnyNodeRef::ExprAttribute(_) | AnyNodeRef::ExprSubscript(_) | AnyNodeRef::ExprStarred(_));
            TraversalSignal::Traverse
        }
    }
    let mut f = Finder(false);
    f.visit_expr(e);
    f.0
}

/// The change for a variable, with the uses of a module's variable in other files.
fn inlined(db: &ProjectDatabase, s: &Source, v: &Variable) -> Result<Change, String> {
    let mut change = Change::default();
    let own = variable(s, v)?;
    // Nothing imports a notebook.
    if v.function.is_none() && !s.text.is_notebook() {
        elsewhere(db, s, v, &mut change)?;
    }
    change.add(db, s.file, own);
    Ok(change)
}

/// A value that needs nothing of its module goes to other files too.
fn elsewhere(db: &ProjectDatabase, s: &Source, v: &Variable, change: &mut Change) -> Result<(), String> {
    let name = v.name.as_str();
    if s.body().iter().flat_map(relocate::listed).any(|l| l == name) {
        return Err(format!("`__all__` offers `{name}` to others"));
    }
    if [format!("'{name}'"), format!("\"{name}\"")].iter().any(|q| s.text.as_str().contains(q)) {
        return Err(format!("`{name}` is in a string of this file, so something may look for it by name"));
    }
    let others: Vec<File> = db.project_files().filter(|f| *f != s.file && text::has_word(source_text(db, *f).as_str(), name)).collect();
    if others.is_empty() {
        return Ok(());
    }
    let start = covering_node(s.parsed.syntax().into(), v.statement.range()).node().start();
    let at = match v.statement {
        Stmt::Assign(a) => a.targets.first().map_or(start, Ranged::start),
        _ => start,
    };
    let mut by_file: FxHashMap<File, Vec<TextRange>> = FxHashMap::default();
    let mut known = FxHashSet::default();
    for r in ty_ide::find_references(db, db.program_file(s.file), at, true).unwrap_or_default() {
        if known.insert((r.file(), r.range())) && r.file() != s.file {
            by_file.entry(r.file()).or_default().push(r.range());
        }
    }
    // `patch("package.module.NAME")`.
    let whole = format!("{}.{name}", imports::last(&module_name(s)));
    for f in others {
        let t = Source::new(db, f);
        let quoted = Strings::with(&t, &whole);
        if let Some(at) = quoted {
            return Err(format!("{}: a string names it", t.place(at)));
        }
    }
    if let Some(place) = signature::unknown_receivers(db, name, &known).first() {
        return Err(format!("{place}: this may be it, but the type before `.{name}` is unknown"));
    }
    let value = extract::standing(s, v.value);
    let needs = scopes::free_in(v.value, s.text.as_str()).into_iter().next();
    let d = does(&Selected::Expression(v.value));
    let mut files: Vec<_> = by_file.into_iter().collect();
    files.sort_by_key(|(f, _)| f.path(db).as_str().to_string());
    for (file, ranges) in files {
        let t = Source::new(db, file);
        let mut edits = Edits::new();
        for r in ranges {
            let place = t.place(r.start());
            if let Some(n) = &needs {
                return Err(format!("{place}: `{name}` is used there too, and its value needs `{}`, which that file may not have", n.name));
            }
            if d.calls || makes_object(v.value) {
                return Err(format!("{place}: `{name}` is used there too, and its value would be made again"));
            }
            let node = covering_node(t.parsed.syntax().into(), r);
            let all: Vec<AnyNodeRef> = node.ancestors().collect();
            if let Some(AnyNodeRef::Alias(a)) = all.iter().find(|n| matches!(n, AnyNodeRef::Alias(_))) {
                if a.asname.is_some() || a.name.range() != r {
                    return Err(format!("{place}: `{name}` has another name there"));
                }
                if t.body().iter().flat_map(relocate::listed).any(|l| l == name) || text::disk_path(db, file).is_some_and(is_init) {
                    return Err(format!("{place}: that file offers `{name}` to others"));
                }
                edits.extend(without_import(&t, r, name)?);
                continue;
            }
            let use_at = all.iter().find_map(|n| match n {
                AnyNodeRef::ExprAttribute(a) if a.attr.range() == r && a.ctx.is_load() && certainty::module(&t.model, &a.value).is_some() => Some(a.range()),
                AnyNodeRef::ExprName(n) if n.range() == r && n.ctx.is_load() => Some(r),
                _ => None,
            });
            let use_at = use_at.ok_or_else(|| format!("{place}: `{name}` is more than read there"))?;
            edits.push((use_at, placed(&t, use_at, &value, v.value)?));
        }
        change.add(db, file, edits);
    }
    Ok(())
}

/// Looks for a string with some text.
struct Strings<'a> {
    text: &'a str,
    found: Option<TextSize>,
}

impl Strings<'_> {
    fn with(s: &Source, text: &str) -> Option<TextSize> {
        if !s.text.as_str().contains(text) {
            return None;
        }
        let mut f = Strings { text, found: None };
        s.body().iter().for_each(|b| f.visit_stmt(b));
        f.found
    }
}

impl<'a> SourceOrderVisitor<'a> for Strings<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if let AnyNodeRef::ExprStringLiteral(l) = node
            && !l.value.to_str().contains(char::is_whitespace)
            && text::has_word(l.value.to_str(), self.text)
        {
            self.found.get_or_insert(l.start());
        }
        TraversalSignal::Traverse
    }
}

fn variable(s: &Source, v: &Variable) -> Result<Edits, String> {
    let all = s.text.as_str();
    let (name, e) = (&v.name, v.value);
    let body: &[Stmt] = v.function.map_or(s.body(), |f| &f.body);
    let list = list_of(s, v.statement).ok_or("it is not set by a statement of its own")?;
    let uses: Vec<scopes::Free> = scopes::read(body, all).into_iter().filter(|f| f.name == *name).collect();
    let after: Vec<&Stmt> = list.iter().filter(|b| b.start() >= v.statement.end()).collect();
    let end = after.last().map_or(v.statement.end(), |b| b.end());
    for u in &uses {
        if u.range.start() < v.statement.end() || u.range.start() > end {
            return Err(format!("{}: `{name}` is read there, where it may have another value or none", s.place(u.range.start())));
        }
        if u.is_type {
            return Err(format!("{}: `{name}` is a type there", s.place(u.range.start())));
        }
    }
    let d = does(&Selected::Expression(e));
    if d.yields.is_some() || d.sets_in_expression {
        return Err("its value does more than be computed".to_string());
    }
    let is_once = d.calls || d.awaits.is_some();
    if uses.is_empty() && is_once {
        return Ok(vec![(TextRange::new(v.statement.start(), e.start()), String::new())]);
    }
    if uses.len() > 1 && (is_once || makes_object(e)) {
        return Err(format!("its value would be made {} times instead of once", uses.len()));
    }
    // Nothing on the way may change what the value depends on.
    let last = uses.last().map_or(end, |u| u.range.end());
    let between: Vec<&&Stmt> = after.iter().filter(|b| b.start() < last).collect();
    let frees: FxHashSet<String> = scopes::free_in(e, all).into_iter().map(|f| f.name).collect();
    for b in &between {
        let set = scopes::bound(std::slice::from_ref(b));
        if let Some((n, at)) = set.iter().find(|(n, _)| frees.contains(n)) {
            return Err(format!("{}: `{n}` gets another value before `{name}` is read", s.place(at.start())));
        }
    }
    let is_free = !is_once && !reads_objects(e);
    if !is_free {
        let holds_last = between.last().copied();
        for b in &between {
            let is_simple = !matches!(b, Stmt::For(_) | Stmt::While(_) | Stmt::With(_) | Stmt::Try(_) | Stmt::FunctionDef(_) | Stmt::ClassDef(_) | Stmt::If(_) | Stmt::Match(_));
            let does_something = does(&Selected::Statements(std::slice::from_ref(b))).calls || extract::changes_objects(b);
            let is_last = holds_last.is_some_and(|l| l.range() == b.range());
            if !is_last && does_something || is_last && !is_simple && !is_in_head(b, &uses) && does_something {
                return Err(format!("{}: what happens there may change its value", s.place(b.start())));
            }
        }
    }
    let mut edits: Edits = Vec::new();
    for u in &uses {
        if u.is_late && !is_free {
            return Err(format!("{}: it would be computed when that function runs", s.place(u.range.start())));
        }
        if let Some(a) = around(s, u.range) {
            if let Some(f) = frees.iter().find(|f| a.inner.contains(*f) || a.functions.iter().take_while(|x| v.function.is_none_or(|y| x.range() != y.range())).any(|x| extract::variables(&[*x]).contains(*f))) {
                return Err(format!("{}: `{f}` means something else there", s.place(u.range.start())));
            }
            if is_once && a.in_comprehension {
                return Err(format!("{}: it would be computed for each item", s.place(u.range.start())));
            }
        }
        edits.push((u.range, placed(s, u.range, &extract::standing(s, e), e)?));
    }
    edits.push(gone(s, v.statement));
    Ok(edits)
}

/// Whether everything is read in the first line of a compound statement, before its body runs.
fn is_in_head(b: &Stmt, uses: &[scopes::Free]) -> bool {
    let body = match b {
        Stmt::If(i) => &i.body,
        Stmt::For(i) => &i.body,
        Stmt::With(i) => &i.body,
        _ => return false,
    };
    body.first().is_some_and(|f| uses.iter().all(|u| u.range.end() <= f.start()))
}

fn module_name(s: &Source) -> String {
    let path = text::disk_path(s.db, s.file);
    path.and_then(|p| module_at(&moving::roots(s.db, s.file), p)).unwrap_or_default()
}

/// Takes a statement out with its line, or leaves `pass` where it was alone.
fn gone(s: &Source, statement: &Stmt) -> (TextRange, String) {
    let line = TextRange::new(s.line_start(statement.start()), s.line_end(statement.end()));
    let is_alone = list_of(s, statement).is_some_and(|l| l.len() == 1);
    let rest = s.str(TextRange::new(statement.end(), line.end())).trim();
    match indent_of(s, statement.start()) {
        Some(_) if !is_alone && (rest.is_empty() || rest.starts_with('#')) => (line, String::new()),
        _ => (statement.range(), "pass".to_string()),
    }
}

/// A value where a name was, in parentheses where they are needed.
fn placed(s: &Source, at: TextRange, value: &str, e: &Expr) -> Result<String, String> {
    let node = covering_node(s.parsed.syntax().into(), at);
    let mut in_string = false;
    let mut parent = None;
    for n in node.ancestors() {
        match n {
            AnyNodeRef::InterpolatedElement(i) => {
                if i.debug_text.is_some() {
                    return Err(format!("{}: `=` in the string shows its name", s.place(at.start())));
                }
                in_string = true;
            }
            _ if n.range() != at && parent.is_none() => parent = Some(n),
            _ => {}
        }
        if n.is_statement() {
            break;
        }
    }
    if in_string && value.contains(['"', '\'', '\\', '\n', '#', '{', ':']) {
        return Err(format!("{}: its value can't stand in the string", s.place(at.start())));
    }
    let is_atom = matches!(
        e,
        Expr::Name(_) | Expr::Call(_) | Expr::Attribute(_) | Expr::Subscript(_) | Expr::List(_) | Expr::Dict(_) | Expr::Set(_) | Expr::ListComp(_) | Expr::SetComp(_)
            | Expr::DictComp(_) | Expr::BooleanLiteral(_) | Expr::NoneLiteral(_) | Expr::EllipsisLiteral(_)
    ) || matches!(e, Expr::StringLiteral(l) if l.as_single_part_string().is_some())
        || matches!(e, Expr::Generator(g) if g.parenthesized)
        || matches!(e, Expr::NumberLiteral(_)) && !matches!(parent, Some(AnyNodeRef::ExprAttribute(_)));
    let own = e.range().len() == text::size(value.len());
    let has_own = value.starts_with('(') && !own;
    // `f(x)`, `x = y`, `[x]`: nothing around it could take a part of it.
    let is_apart = match parent {
        Some(AnyNodeRef::Arguments(_) | AnyNodeRef::Keyword(_) | AnyNodeRef::StmtReturn(_) | AnyNodeRef::StmtExpr(_) | AnyNodeRef::ExprList(_) | AnyNodeRef::StmtIf(_)) => true,
        Some(AnyNodeRef::StmtAssign(_) | AnyNodeRef::StmtAnnAssign(_) | AnyNodeRef::StmtAugAssign(_)) => true,
        Some(AnyNodeRef::ExprSubscript(x)) => x.slice.range() == at,
        _ => false,
    };
    let is_open = matches!(e, Expr::Tuple(_)) && !value.starts_with('(') || e.is_named_expr() || e.is_yield_expr() || e.is_starred_expr();
    Ok(if is_atom || has_own || is_apart && !is_open || matches!(e, Expr::Tuple(t) if t.parenthesized) { value.to_string() } else { format!("({value})") })
}

/// The code of a function, as it can stand elsewhere.
struct Code<'a> {
    function: &'a ast::StmtFunctionDef,
    /// Without its documentation and the `return` at the end.
    statements: &'a [Stmt],
    value: Option<&'a Expr>,
}

impl<'a> Code<'a> {
    fn of(s: &Source, f: &'a ast::StmtFunctionDef) -> Result<Self, String> {
        let place = || s.place(f.name.start());
        let mut body: &[Stmt] = &f.body;
        if body.first().is_some_and(imports::is_docstring) {
            body = &body[1..];
        }
        let mut value = None;
        if let Some((Stmt::Return(r), rest)) = body.split_last() {
            (value, body) = (r.value.as_deref(), rest);
        }
        let d = does(&Selected::Statements(body));
        let of_value = value.map(|v| does(&Selected::Expression(v)));
        if let Some(r) = d.returns {
            return Err(format!("{}: `return` is not only at the end", s.place(r.start())));
        }
        if d.yields.is_some() || of_value.as_ref().is_some_and(|d| d.yields.is_some()) {
            return Err(format!("{}: it is a generator", place()));
        }
        if d.needs_class || d.reads_locals.is_some() || d.declares.is_some() || of_value.is_some_and(|d| d.needs_class || d.reads_locals.is_some()) {
            return Err(format!("{}: its code only works in it", place()));
        }
        if f.name.starts_with("__") && f.name.ends_with("__") {
            return Err(format!("{}: Python calls it itself", place()));
        }
        if let Some((_, at)) = decorators(f).find(|(n, _)| *n != "staticmethod") {
            return Err(format!("{}: `{}` changes what it is", s.place(at.start()), s.str(at)));
        }
        if f.parameters.vararg.is_some() || f.parameters.kwarg.is_some() {
            return Err(format!("{}: it takes any number of arguments", place()));
        }
        if body.iter().all(|b| matches!(b, Stmt::Expr(e) if e.value.is_ellipsis_literal_expr())) && !body.is_empty() && value.is_none() {
            return Err(format!("{}: it has no code", place()));
        }
        Ok(Self { function: f, statements: body, value })
    }
}

/// A call to replace.
struct Site<'a> {
    call: &'a ast::ExprCall,
    /// The call with its `await`.
    whole: TextRange,
    statement: &'a Stmt,
}

fn function(db: &ProjectDatabase, s: &Source, range: TextRange) -> Result<Change, String> {
    let f = function_at(s.body(), signature::chosen(s, range)).ok_or("no function is defined here")?;
    let code = Code::of(s, f.function)?;
    let name = f.function.name.as_str();
    if let Some(c) = f.class {
        let family = signature::family(db, s, &f)?;
        if family.members.len() > 1 {
            return Err(format!("`{name}` has overrides, so the class decides which one runs"));
        }
        if c.name.as_str().is_empty() {
            return Err("the class has no name".to_string());
        }
    }
    let references = ty_ide::find_references(db, db.program_file(s.file), f.function.name.start(), true).unwrap_or_default();
    let mut by_file: FxHashMap<File, Vec<TextRange>> = FxHashMap::default();
    let mut known = FxHashSet::default();
    for r in &references {
        let is_itself = r.file() == s.file && r.range() == f.function.name.range();
        if known.insert((r.file(), r.range())) && !is_itself {
            by_file.entry(r.file()).or_default().push(r.range());
        }
    }
    if f.class.is_some()
        && let Some(place) = signature::unknown_receivers(db, name, &known).first()
    {
        return Err(format!("{place}: this may call it, but the type before `.{name}` is unknown"));
    }
    // `get` may be any word, `make_cart` is this function.
    let is_seen = f.class.is_some() || s.body().iter().any(|b| b.range() == f.function.range());
    if is_seen
        && name.trim_matches('_').contains('_')
        && let Some(place) = crate::members::quoted(db, name).first()
    {
        return Err(format!("{place}: a string names it"));
    }
    let roots = moving::roots(db, s.file);
    let module = |s: &Source| {
        let path = text::disk_path(db, s.file)?;
        Some((module_at(&roots, path)?, is_init(path)))
    };
    let own_module = module(s).unwrap_or_default();
    let own_names: FxHashSet<String> = scopes::bound(s.body()).into_iter().map(|(n, _)| n).collect();
    let mut change = Change::default();
    let region = f.function.range();
    let mut is_called = false;
    for (file, ranges) in &by_file {
        let t = Source::new(db, *file);
        let is_own = *file == s.file;
        let mut edits: Edits = Vec::new();
        let mut sites: Vec<Site> = Vec::new();
        let mut aliases: Vec<TextRange> = Vec::new();
        for r in ranges {
            if is_own && region.contains_range(*r) {
                return Err(format!("{}: it calls itself", t.place(r.start())));
            }
            match site(&t, *r, &code)? {
                Some(x) => sites.push(x),
                None => aliases.push(*r),
            }
        }
        is_called |= !sites.is_empty();
        // Names that the code needs, for a file that may not have them.
        let mut names: Vec<String> = Vec::new();
        for f in scopes::free(&f.function.body, s.text.as_str()).into_iter().chain(defaults(s, f.function)) {
            let is_parameter = code.function.parameters.iter().any(|p| p.name().as_str() == f.name);
            if !is_parameter && !names.contains(&f.name) {
                names.push(f.name);
            }
        }
        for x in &sites {
            let own = around(&t, x.call.range()).map(|a| {
                let mut all = extract::variables(&a.functions);
                all.extend(a.inner);
                all
            });
            // Its own function's variables, when it is defined inside of one.
            let home = around(s, f.function.name.range()).map(|a| extract::variables(&a.functions)).unwrap_or_default();
            if let Some(n) = names.iter().find(|n| own.as_ref().is_some_and(|o| o.contains(*n)) && !home.contains(*n)) {
                return Err(format!("{}: `{n}` means something else there", t.place(x.call.start())));
            }
        }
        if !is_own && !sites.is_empty() {
            let wanted: Vec<&str> = names.iter().map(String::as_str).filter(|n| own_names.contains(*n)).collect();
            if let Some(n) = names.iter().find(|n| !own_names.contains(*n) && !is_python_builtin(n, 14, false)) {
                return Err(format!("`{n}` only exists in {}", own_module.0));
            }
            let to = module(&t).unwrap_or_default();
            edits.extend(relocate::bring((s, &own_module.0, own_module.1), (&t, &to.0, to.1), &wanted)?);
        }
        // The inner ones first: their text goes into the outer ones.
        sites.sort_by_key(|x| std::cmp::Reverse(x.call.start()));
        for x in &sites {
            replace(s, &code, f.class.is_some(), &t, x, &mut edits)?;
        }
        for a in &aliases {
            edits.extend(without_import(&t, *a, name)?);
        }
        if is_own {
            edits.push(without_function(s, f.function)?);
        }
        change.add(db, *file, edits);
    }
    if !is_called {
        return Err(format!("nothing in the project calls `{name}`"));
    }
    if !by_file.contains_key(&s.file) {
        change.add(db, s.file, vec![without_function(s, f.function)?]);
    }
    let names = |p: &ruff_db::system::SystemPath| module_at(&roots, p);
    if let Some(why) = cycles::new_failure(db, &change, &names, &names) {
        return Err(why);
    }
    Ok(change)
}

fn defaults(s: &Source, f: &ast::StmtFunctionDef) -> Vec<scopes::Free> {
    f.parameters.iter().filter_map(|p| p.default()).flat_map(|d| scopes::free_in(d, s.text.as_str())).collect()
}

pub fn without_function(s: &Source, f: &ast::StmtFunctionDef) -> Result<(TextRange, String), String> {
    let statement = extract::innermost(s.body(), f.name.range()).ok_or("the function is not found")?;
    let list = list_of(s, statement).unwrap_or(&[]);
    if list.len() == 1 {
        return Ok((statement.range(), "pass".to_string()));
    }
    let before = list.iter().rev().find(|b| b.end() <= statement.start());
    // The decorators belong to it.
    let lines = whole_lines(s, statement, before)?;
    let is_last = list.last().is_some_and(|l| l.range() == statement.range());
    if !is_last {
        return Ok((relocate::without_gap(s, lines), String::new()));
    }
    // The gap above goes with the last one.
    let above = s.str(TextRange::new(before.map_or(TextSize::new(0), |b| s.line_end(b.end())), lines.start()));
    let empty = above.len() - above.trim_end_matches(['\n', ' ', '\t']).len();
    Ok((TextRange::new(lines.start() - text::size(empty), lines.end()), String::new()))
}

/// The lines of a statement at any depth, with its comments.
pub fn whole_lines(s: &Source, statement: &Stmt, before: Option<&Stmt>) -> Result<TextRange, String> {
    let indent = indent_of(s, statement.start()).ok_or_else(|| format!("{}: there is more than one statement on the line", s.place(statement.start())))?;
    let floor = before.map_or(TextSize::new(0), |b| s.line_end(b.end()));
    let mut start = s.line_start(statement.start());
    while start > floor {
        let above = s.line_start(start - TextSize::new(1));
        let line = s.str(TextRange::new(above, start));
        if above < floor || above == TextSize::new(0) || !line.starts_with(&format!("{indent}#")) {
            break;
        }
        start = above;
    }
    Ok(TextRange::new(start, s.line_end(statement.end())))
}

/// The edits that take an imported name out.
pub fn without_import(s: &Source, at: TextRange, name: &str) -> Result<Edits, String> {
    let node = covering_node(s.parsed.syntax().into(), at);
    let statement = node.ancestors().find(|n| n.is_statement());
    let (names, range) = match statement {
        Some(AnyNodeRef::StmtImportFrom(i)) => (&i.names, i.range()),
        _ => return Err(format!("{}: `{name}` is not called there but handed on", s.place(at.start()))),
    };
    let away: Vec<usize> = (0..names.len()).filter(|i| names[*i].range().contains_range(at)).collect();
    if away.len() < names.len() {
        return Ok(imports::without_names(names, &away));
    }
    let statement = extract::innermost(s.body(), at).ok_or("the import is not found")?;
    Ok(vec![if indent_of(s, range.start()).is_some() { gone(s, statement) } else { (range, "pass".to_string()) }])
}

/// None for an import.
fn site<'a>(t: &'a Source, range: TextRange, code: &Code) -> Result<Option<Site<'a>>, String> {
    let name = code.function.name.as_str();
    let handed_on = || format!("{}: `{name}` is not called there but handed on", t.place(range.start()));
    let node = covering_node(t.parsed.syntax().into(), range);
    let all: Vec<AnyNodeRef<'a>> = node.ancestors().collect();
    if all.iter().any(|n| matches!(n, AnyNodeRef::Alias(_))) {
        return Ok(None);
    }
    let mut i = all.iter().position(|n| n.is_expression()).ok_or_else(handed_on)?;
    if matches!(all.get(i + 1), Some(AnyNodeRef::ExprAttribute(a)) if a.attr.range() == range) {
        i += 1;
    }
    let Some(AnyNodeRef::ExprCall(call)) = all.get(i + 1) else { return Err(handed_on()) };
    if call.func.range() != all[i].range() {
        return Err(handed_on());
    }
    let whole = match (code.function.is_async, all.get(i + 2)) {
        (true, Some(AnyNodeRef::ExprAwait(a))) => a.range(),
        (true, _) => return Err(format!("{}: it is not awaited there", t.place(range.start()))),
        (false, _) => call.range(),
    };
    let statement = extract::innermost(t.body(), range).ok_or_else(handed_on)?;
    if all.iter().any(|n| matches!(n, AnyNodeRef::Decorator(_))) {
        return Err(handed_on());
    }
    Ok(Some(Site { call, whole, statement }))
}

fn is_plain(e: &Expr) -> bool {
    match e {
        Expr::Name(_) => true,
        Expr::Attribute(a) => is_plain(&a.value),
        Expr::UnaryOp(u) => u.operand.is_literal_expr(),
        _ => e.is_literal_expr(),
    }
}

/// How a name in the code of the function is written at the call.
struct Given {
    text: String,
    is_plain: bool,
    /// Whether it needs no parentheses anywhere.
    is_atom: bool,
}

fn replace(s: &Source, code: &Code, is_method: bool, t: &Source, x: &Site, edits: &mut Edits) -> Result<(), String> {
    let all = s.text.as_str();
    let f = code.function;
    let place = || t.place(x.call.start());
    let inner = |r: TextRange, edits: &Edits| {
        let own: Edits = edits.iter().filter(|(e, _)| r.contains_range(*e)).map(|(e, new)| (*e - r.start(), new.clone())).collect();
        cycles::apply(&t.text.as_str()[r], &relocate::sorted(own))
    };
    let is_static = decorators(f).any(|(n, _)| n == "staticmethod");
    let parameters: Vec<&ast::ParameterWithDefault> = f.parameters.iter_non_variadic_params().collect();
    let positional = f.parameters.posonlyargs.len() + f.parameters.args.len();
    let mut given: FxHashMap<String, Given> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();
    let outer = AnyNodeRef::Arguments(&x.call.arguments);
    let value = |e: &Expr, edits: &Edits| {
        let range = parenthesized_range(ExprRef::from(e), outer, t.parsed.tokens(t.db)).filter(|r| *r != x.call.arguments.range()).unwrap_or(e.range());
        let text = inner(range, edits);
        let is_atom = range != e.range() || is_plain(e) || matches!(e, Expr::Call(_) | Expr::Subscript(_) | Expr::Attribute(_) | Expr::List(_) | Expr::Dict(_));
        Given { is_plain: is_plain(e), is_atom, text }
    };
    let mut next = 0;
    if is_method && !is_static {
        let Expr::Attribute(a) = &*x.call.func else { return Err(format!("{}: it is not called on an object there", place())) };
        use ty_python_semantic::HasType;
        if matches!(a.value.inferred_type(&t.model), Some(ty_python_semantic::types::Type::ClassLiteral(_))) {
            return Err(format!("{}: it is called on the class there", place()));
        }
        if a.value.is_call_expr() && t.str(a.value.range()).starts_with("super(") {
            return Err(format!("{}: `super()` is no object", place()));
        }
        let first = parameters.first().ok_or("the method takes no object")?;
        order.push(first.name().to_string());
        given.insert(first.name().to_string(), value(&a.value, edits));
        next = 1;
    }
    for a in &x.call.arguments.args {
        let p = parameters.get(next).filter(|_| next < positional && !a.is_starred_expr());
        let p = p.ok_or_else(|| format!("{}: its arguments can't be told apart", place()))?;
        order.push(p.name().to_string());
        given.insert(p.name().to_string(), value(a, edits));
        next += 1;
    }
    for k in &x.call.arguments.keywords {
        let p = k.arg.as_ref().filter(|n| parameters.iter().any(|p| p.name().as_str() == n.as_str()));
        let p = p.ok_or_else(|| format!("{}: its arguments can't be told apart", place()))?;
        order.push(p.to_string());
        given.insert(p.to_string(), value(&k.value, edits));
    }
    for p in &parameters {
        let name = p.name().to_string();
        if given.contains_key(&name) {
            continue;
        }
        let d = p.default().ok_or_else(|| format!("{}: `{name}` is not given", place()))?;
        if !is_plain(d) && !matches!(d, Expr::Tuple(t) if t.elts.is_empty()) {
            return Err(format!("{}: `{name}` is not given, and its default is made only once", place()));
        }
        order.push(name.clone());
        given.insert(name, Given { text: all[d.range()].to_string(), is_plain: true, is_atom: !d.is_unary_op_expr() });
    }

    let reads = scopes::read(&f.body, all);
    let set: Vec<String> = scopes::bound(code.statements).into_iter().map(|(n, _)| n).collect();
    let count = |n: &str| reads.iter().filter(|r| r.name == n).count();
    let is_changed = |n: &str| set.iter().any(|b| b == n);
    let is_value_only = code.statements.is_empty();

    if is_value_only {
        for n in &order {
            let g = &given[n];
            let is_late = reads.iter().any(|r| r.name == *n && r.is_late);
            if !g.is_plain && (count(n) != 1 || is_late) {
                return Err(format!("{}: `{}` would be computed {} times", place(), g.text, count(n)));
            }
        }
    } else {
        // The call has to be all that its statement does.
        let is_whole = match x.statement {
            Stmt::Expr(e) => e.value.range() == x.whole,
            Stmt::Assign(a) => a.value.range() == x.whole,
            Stmt::AnnAssign(a) => a.value.as_ref().is_some_and(|v| v.range() == x.whole),
            Stmt::AugAssign(a) => a.value.range() == x.whole && a.target.is_name_expr(),
            Stmt::Return(r) => r.value.as_ref().is_some_and(|v| v.range() == x.whole),
            _ => false,
        };
        if !is_whole {
            return Err(format!("{}: its code is more than one expression, and the call is only a part of the statement", place()));
        }
    }

    // Names of its own that the caller has too.
    let mut taken: FxHashSet<String> = around(t, x.call.range()).map(|a| extract::mentioned(t, &a)).unwrap_or_default();
    let mut names: FxHashMap<String, Given> = FxHashMap::default();
    let mut lines: Vec<String> = Vec::new();
    let mut fresh = |n: &str| {
        let new = std::iter::once(n.to_string()).chain((2..).map(|i| format!("{n}_{i}"))).find(|c| !taken.contains(c)).unwrap_or_default();
        taken.insert(new.clone());
        new
    };
    if !is_value_only {
        for n in &order {
            let g = &given[n];
            let is_late = reads.iter().any(|r| r.name == *n && r.is_late);
            let is_stable = g.is_plain && !g.text.contains('.') || !set.iter().any(|b| g.text.split('.').next() == Some(b));
            if g.is_plain && !is_changed(n) && is_stable && !is_late {
                names.insert(n.clone(), Given { text: g.text.clone(), is_plain: true, is_atom: g.is_atom });
            } else {
                // `x = x` where the caller's own variable can serve.
                let new = fresh(n);
                lines.push(format!("{new} = {}", g.text));
                names.insert(n.clone(), Given { text: new, is_plain: true, is_atom: true });
            }
        }
        for b in &set {
            if !names.contains_key(b) {
                let new = fresh(b);
                names.insert(b.clone(), Given { text: new, is_plain: true, is_atom: true });
            }
        }
    } else {
        names = given;
    }

    // The new text of a part of the function.
    let written = |range: TextRange| -> Result<Edits, String> {
        let mut own: Edits = Vec::new();
        for r in reads.iter().filter(|r| range.contains_range(r.range)) {
            let Some(g) = names.get(&r.name) else { continue };
            if g.text == r.name {
                continue;
            }
            own.push((r.range, fitted(s, r.range, g)?));
        }
        for (n, at) in scopes::bound(code.statements).iter().filter(|(_, at)| range.contains_range(*at)) {
            if let Some(g) = names.get(n)
                && g.text != *n
            {
                let text = s.str(*at);
                let is_import = covering_node(s.parsed.syntax().into(), *at).ancestors().any(|a| matches!(a, AnyNodeRef::Alias(_)));
                let new = match text.strip_suffix(n.as_str()) {
                    Some("") if is_import => format!("{n} as {}", g.text),
                    Some("") => g.text.clone(),
                    Some(before) if is_import && before.ends_with(char::is_whitespace) => format!("{before}{}", g.text),
                    _ => return Err(format!("{}: `{n}` can't get another name there", s.place(at.start()))),
                };
                own.push((*at, new));
            }
        }
        let mut own = relocate::sorted(own);
        own.dedup();
        Ok(own)
    };
    let value_text = match code.value {
        Some(v) => {
            let text = extract::standing(s, v);
            let is_wrapped = text.len() != v.range().len().to_usize();
            let own: Edits = written(v.range())?.into_iter().map(|(r, n)| (r - v.start(), n)).collect();
            let new = cycles::apply(&all[v.range()], &own);
            if is_wrapped { format!("({new})") } else { new }
        }
        None => "None".to_string(),
    };
    if is_value_only {
        let new = match code.value {
            Some(v) if v.is_starred_expr() => return Err("its value is no expression".to_string()),
            Some(v) => placed(t, x.whole, &value_text, v)?,
            None => value_text,
        };
        edits.retain(|(e, _)| !x.whole.contains_range(*e));
        // A statement that is only a value does nothing.
        let is_idle = matches!(x.statement, Stmt::Expr(e) if e.value.range() == x.whole) && code.value.is_none_or(is_plain);
        edits.push(if is_idle { gone(t, x.statement) } else { (x.whole, new) });
        return Ok(());
    }
    let indent = indent_of(t, x.statement.start()).ok_or_else(|| format!("{}: there is more on the line", place()))?;
    let from = indent_of(s, code.statements[0].start()).ok_or("its code is on one line")?;
    let range = TextRange::new(code.statements[0].start(), code.statements[code.statements.len() - 1].end());
    let changed = written(range)?;
    lines.push(shifted_with(s, range, from, &changed));
    let head = t.str(TextRange::new(x.statement.start(), x.whole.start())).to_string();
    match x.statement {
        Stmt::Expr(_) => {
            if let Some(v) = code.value
                && does(&Selected::Expression(v)).calls
            {
                lines.push(value_text);
            }
        }
        _ => lines.push(format!("{head}{value_text}{}", t.str(TextRange::new(x.whole.end(), x.statement.end())))),
    }
    let mut new = String::new();
    for (n, l) in lines.iter().enumerate() {
        if n > 0 {
            new += &format!("\n{indent}");
        }
        new += l;
    }
    edits.retain(|(e, _)| !x.statement.range().contains_range(*e));
    edits.push((x.statement.range(), new.replace('\u{1}', indent)));
    Ok(())
}

/// Code with changes in it, with a mark where each line of its own starts at the depth of `from`.
pub fn shifted_with(s: &Source, range: TextRange, from: &str, changed: &Edits) -> String {
    let marked = extract::shifted(s, range, from, "\u{1}");
    let marked = marked.strip_prefix('\u{1}').unwrap_or(&marked).to_string();
    // The places of the changes, moved by what the lines lost and won.
    let old = s.str(range);
    let mut out = String::new();
    let (mut lines_old, mut at) = (old.split_inclusive('\n'), range.start());
    for new_line in marked.split_inclusive('\n') {
        let Some(old_line) = lines_old.next() else { break };
        let line = TextRange::at(at, text::size(old_line.len()));
        let tail = old_line.len().min(new_line.trim_start_matches('\u{1}').len());
        let lost = old_line.len() - tail;
        let start = line.start() + text::size(lost);
        let own: Edits = changed.iter().filter(|(r, _)| line.contains_range(*r) && r.start() >= start).map(|(r, t)| (*r - start, t.clone())).collect();
        if new_line.starts_with('\u{1}') {
            out.push('\u{1}');
        }
        out.push_str(&cycles::apply(&old_line[lost..], &own));
        at = line.end();
    }
    out
}

/// What is given for a parameter, where the parameter is read.
fn fitted(s: &Source, at: TextRange, g: &Given) -> Result<String, String> {
    let node = covering_node(s.parsed.syntax().into(), at);
    let mut in_string = false;
    for n in node.ancestors() {
        if let AnyNodeRef::InterpolatedElement(i) = n {
            in_string = true;
            if i.debug_text.is_some() {
                return Err(format!("{}: `=` in the string shows its name", s.place(at.start())));
            }
        }
    }
    if in_string && g.text.contains(['"', '\'', '\\', '\n', '#', '{', ':']) {
        return Err(format!("{}: `{}` can't stand in the string", s.place(at.start()), g.text));
    }
    let parent = node.ancestors().find(|n| n.range() != at);
    let is_apart = matches!(parent, Some(AnyNodeRef::Arguments(_) | AnyNodeRef::Keyword(_) | AnyNodeRef::StmtReturn(_) | AnyNodeRef::StmtAssign(_)));
    let is_number = g.text.starts_with(|c: char| c.is_ascii_digit()) && matches!(parent, Some(AnyNodeRef::ExprAttribute(_)));
    Ok(if (g.is_atom && !is_number) || is_apart { g.text.clone() } else { format!("({})", g.text) })
}
