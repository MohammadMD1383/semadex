//! Writes out the types that functions have: what they return, and what their parameters get from
//! defaults, base classes and calls.

use crate::actions::Offer;
use crate::annotation::{self, Spot, Writer};
use crate::imports::{Edits, ProjectFiles, Source, in_each, is_docstring};
use crate::members::{self, class_at, is_ours};
use crate::moving::{self, Change};
use crate::names::Names;
use crate::signature::{Place, chosen, decorators, function_at};
use crate::{relocate, scopes, text};
use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use ty_project::ProjectDatabase;
use ty_python_semantic::types::certainty;
use ty_python_semantic::types::written::{self, Written};

pub const WHAT: &str = "annotate";

type Done = Result<(Change, Option<String>), String>;
/// What the calls give each parameter of a function. None where one of them isn't known.
type Given = FxHashMap<(File, TextRange), FxHashMap<String, Option<Vec<Written>>>>;

/// More than this isn't one type any more, but anything.
const MANY: usize = 4;

pub fn offers(db: &ProjectDatabase, file: File, range: TextRange) -> Vec<Offer> {
    if !is_ours(db, file) {
        return vec![];
    }
    let s = Source::new(db, file);
    let Some(f) = function_at(s.body(), chosen(&s, range)) else { return vec![] };
    let is_open = |p: &ast::Parameter| p.annotation.is_none();
    let own = usize::from(crate::signature::is_method(&f));
    let lacks = f.function.returns.is_none() || f.function.parameters.iter_non_variadic_params().skip(own).any(|p| is_open(&p.parameter));
    if !lacks {
        return vec![];
    }
    let title = format!("Write out the types of `{}`: what it returns, and what calls give it", f.function.name);
    vec![Offer { what: WHAT, title, kind: "refactor.rewrite.annotate", new_name: None, refused: None }]
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange) -> Done {
    let s = Source::new(db, file);
    let f = function_at(s.body(), chosen(&s, range)).ok_or("no function is defined here")?;
    let name = f.function.name.as_str();
    // Constructors are called by the name of their class.
    let word = if name == "__init__" { f.class.map_or(name, |c| c.name.as_str()) } else { name };
    let files: Vec<File> = db.project_files().filter(|f| source_text(db, *f).as_str().contains(word)).collect();
    let given = given(db, files);
    let names = Names::new(db);
    let mut one = OneFile { db, s: &s, w: Writer::new(&s, &names), given: &given, edits: vec![], done: vec![], left: vec![] };
    one.function(f.function, f.class);
    if one.edits.is_empty() {
        return Err(match one.left.first() {
            Some(l) => format!("no type is known for sure: {}", l.1),
            None => "all types that are known are written already".to_string(),
        });
    }
    let note = one.left.first().map(|l| format!("left open, because no type is known for sure: {}", l.1));
    let mut change = Change::default();
    let edits = one.all();
    change.add(db, file, relocate::with_order(&s, edits));
    Ok((change, note))
}

/// What all calls in these files give.
fn given(db: &ProjectDatabase, files: Vec<File>) -> Given {
    let found = in_each(db, files, |db, file| {
        let s = Source::new(db, file);
        let mut calls = Calls { db, s: &s, out: vec![], parameters: FxHashMap::default() };
        walk_body(&mut calls, s.body());
        calls.out
    });
    let mut all: Given = FxHashMap::default();
    for (at, name, ty) in found.into_iter().flatten() {
        let types = all.entry(at).or_default().entry(name).or_insert_with(|| Some(vec![]));
        match (types.as_mut(), ty) {
            (Some(all), Some(ty)) if !all.contains(&ty) => all.push(ty),
            (Some(_), Some(_)) => {}
            _ => *types = None,
        }
    }
    all
}

type At = (File, TextRange);
/// A function's place, the parameters that a call fills one after another, and all of them.
type Taken = (At, Vec<String>, FxHashSet<String>);

struct Calls<'a, 'db> {
    db: &'db ProjectDatabase,
    s: &'a Source<'db>,
    out: Vec<(At, String, Option<Written>)>,
    /// The function that a call goes to, and its parameters: with one by place, and all of them.
    parameters: FxHashMap<(File, TextRange, bool), Option<Taken>>,
}

impl Calls<'_, '_> {
    fn parameters_of(&mut self, file: File, at: TextRange, is_bound: bool) -> Option<Taken> {
        let db = self.db;
        self.parameters.entry((file, at, is_bound)).or_insert_with(|| {
            if !is_ours(db, file) {
                return None;
            }
            let t = Source::new(db, file);
            let at = match class_at(&t, at) {
                Some(c) => c.body.iter().find_map(|b| b.as_function_def_stmt().filter(|f| f.name.as_str() == "__init__"))?.name.range(),
                None => at,
            };
            let f = function_at(t.body(), at)?;
            let is_static = decorators(f.function).any(|(n, _)| n == "staticmethod");
            let p = &f.function.parameters;
            let own = usize::from(is_bound && !is_static);
            let by_place = p.posonlyargs.iter().chain(&p.args).skip(own).map(|p| p.name().to_string()).collect();
            Some(((file, at), by_place, p.iter_non_variadic_params().map(|p| p.name().to_string()).collect()))
        }).clone()
    }

    fn call(&mut self, c: &ast::ExprCall) -> Option<()> {
        let (file, at, is_bound) = certainty::definition(&self.s.model, &c.func)?;
        let (to, by_place, all) = self.parameters_of(file, at, is_bound)?;
        let s = self.s;
        let mut out: Vec<(String, Option<Written>)> = Vec::new();
        let tell = |out: &mut Vec<(String, Option<Written>)>, name: &str, e: &Expr| {
            let ty = written::of_expression(&s.model, e);
            // A mock stands for something else, and a class of a script has no name elsewhere.
            if ty.as_ref().is_some_and(|t| t.iter().any(|p| p.contains("\u{1}unittest.mock") || p.contains("\u{1}_pytest"))) {
                return;
            }
            let ty = ty.filter(|t| file == s.file || !t.iter().any(|p| p.contains("\u{1}\u{2}")));
            out.push((name.to_string(), ty));
        };
        for (i, e) in c.arguments.args.iter().enumerate() {
            if e.is_starred_expr() {
                by_place[i.min(by_place.len())..].iter().for_each(|n| out.push((n.clone(), None)));
                break;
            }
            if let Some(name) = by_place.get(i) {
                tell(&mut out, name, e);
            }
        }
        for k in &c.arguments.keywords {
            match &k.arg {
                Some(n) if all.contains(n.as_str()) => tell(&mut out, n, &k.value),
                Some(_) => {}
                None => all.iter().filter(|n| !by_place[..c.arguments.args.len().min(by_place.len())].contains(n)).for_each(|n| out.push((n.clone(), None))),
            }
        }
        self.out.extend(out.into_iter().map(|(name, ty)| (to, name, ty)));
        Some(())
    }
}

impl<'n> SourceOrderVisitor<'n> for Calls<'_, '_> {
    fn enter_node(&mut self, node: AnyNodeRef<'n>) -> TraversalSignal {
        match node {
            // What is there to fail says nothing about what is meant.
            AnyNodeRef::StmtWith(w) if w.items.iter().any(|i| self.s.str(i.context_expr.range()).contains("raises(") || self.s.str(i.context_expr.range()).contains("assertRaises")) => return TraversalSignal::Skip,
            AnyNodeRef::ExprCall(c) => _ = self.call(c),
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

struct OneFile<'a, 'db> {
    db: &'db ProjectDatabase,
    s: &'a Source<'db>,
    w: Writer<'a, 'db>,
    given: &'a Given,
    edits: Edits,
    /// The place of a function and how it is written now.
    done: Vec<(TextRange, String)>,
    /// What stays open.
    left: Vec<(TextRange, String)>,
}

/// A function whose code says nothing about what others would do in its place.
fn is_empty(f: &ast::StmtFunctionDef) -> bool {
    f.body.iter().all(|b| {
        is_docstring(b) || b.is_pass_stmt() || b.is_raise_stmt() || matches!(b, Stmt::Expr(e) if e.value.is_ellipsis_literal_expr())
    })
}

impl OneFile<'_, '_> {
    fn all(mut self) -> Edits {
        self.edits.extend(self.w.imports());
        relocate::sorted(self.edits)
    }

    fn function(&mut self, f: &ast::StmtFunctionDef, class: Option<&ast::StmtClassDef>) {
        let has = |name: &str| decorators(f).any(|(n, _)| n == name);
        if has("overload") {
            return;
        }
        let s = self.s;
        let spot = Spot { at: f.start(), is_read: annotation::is_read(f, class) };
        let name = f.name.as_str();
        let above = class.and_then(|c| written::inherited(&s.model, c, name)).filter(|m| m.has_types);
        let is_method = class.is_some() && !has("staticmethod");
        let mut open: Vec<&str> = Vec::new();
        let mut signature: Vec<String> = Vec::new();
        let mut edits: Edits = Vec::new();
        let set: FxHashSet<String> = scopes::bound(&f.body).into_iter().map(|(n, _)| n).collect();
        let given = self.given.get(&(s.file, f.name.range()));
        for (i, p) in f.parameters.iter_non_variadic_params().enumerate() {
            let n = p.name().as_str();
            if i == 0 && is_method {
                continue;
            }
            if let Some(a) = p.annotation() {
                signature.push(format!("{n}: {}", s.str(a.range())));
                continue;
            }
            // A variable that gets something else later has more types than the calls tell.
            let calls = given.and_then(|g| g.get(n)).filter(|_| !set.contains(n) && (!name.starts_with("test") || !is_test(s)));
            let mine = || {
                let default = p.default().map(|d| written::of_expression(&s.model, d));
                let is_none = p.default().is_some_and(Expr::is_none_literal_expr);
                let from_calls = match calls {
                    Some(None) => return None,
                    Some(Some(all)) => all.clone(),
                    None => vec![],
                };
                // `None` alone, or an empty tuple, is a default and no type.
                if from_calls.is_empty() && (is_none || set.contains(n) || !p.default().is_some_and(says_its_type)) {
                    return None;
                }
                let all = match default {
                    Some(d) => written::union(from_calls.into_iter().chain([d?])),
                    None => written::union(from_calls),
                };
                (all.len() <= MANY && all != ["None"]).then_some(all)
            };
            let from_above = above.as_ref().and_then(|m| m.parameters.iter().find(|q| q.name == n)).and_then(|q| q.ty.clone());
            match from_above.or_else(mine).and_then(|t| self.w.text(&t, spot)) {
                Some(ty) => {
                    let end = p.parameter.name.end();
                    match p.default() {
                        Some(d) if s.str(TextRange::new(end, d.start())) == "=" => edits.push((TextRange::new(end, d.start()), format!(": {ty} = "))),
                        _ => edits.push((TextRange::empty(end), format!(": {ty}"))),
                    }
                    signature.push(format!("{n}: {ty}"));
                }
                None => {
                    open.push(n);
                    signature.push(n.to_string());
                }
            }
        }
        let mut result = f.returns.as_ref().map(|r| s.str(r.range()).to_string());
        if result.is_none() {
            let from_above = above.as_ref().and_then(|m| m.returns.clone());
            let ty = if name == "__init__" { Some(vec!["None".to_string()]) } else { from_above.or_else(|| self.returned(f, class)) };
            match ty.and_then(|t| self.w.text(&t, spot)) {
                Some(ty) => {
                    edits.push((TextRange::empty(f.parameters.end()), format!(" -> {ty}")));
                    result = Some(ty);
                }
                None => open.push("the result"),
            }
        }
        let shown = format!("{name}({}){}", signature.join(", "), result.map(|r| format!(" -> {r}")).unwrap_or_default());
        if !open.is_empty() {
            let what: Vec<String> = open.iter().map(|o| if o.contains(' ') { o.to_string() } else { format!("`{o}`") }).collect();
            self.left.push((f.name.range(), format!("{} of `{name}`", what.join(", "))));
        }
        if !edits.is_empty() {
            self.edits.extend(edits);
            self.done.push((f.name.range(), shown));
        }
    }

    /// What it returns, with what those return that take its place in subclasses.
    fn returned(&self, f: &ast::StmtFunctionDef, class: Option<&ast::StmtClassDef>) -> Option<Written> {
        let is_abstract = decorators(f).any(|(n, _)| n == "abstractmethod");
        if is_empty(f) && (class.is_some() || is_abstract) {
            return None;
        }
        let own = written::of_function(&self.s.model, f)?;
        let Some(class) = class else { return Some(own) };
        let mut all = vec![own];
        for (_, below) in members::below(self.db, &Place { file: self.s.file, name: class.name.range() }) {
            let t = Source::new(self.db, below.file);
            let found = class_at(&t, below.name).and_then(|c| c.body.iter().find_map(|b| b.as_function_def_stmt().filter(|g| g.name == f.name)));
            let Some(g) = found else { continue };
            if g.returns.is_some() {
                return None;
            }
            if is_empty(g) {
                continue;
            }
            all.push(written::of_function(&t.model, g).filter(|w| below.file == self.s.file || !w.iter().any(|p| p.contains("\u{1}\u{2}")))?);
        }
        let all = written::union(all);
        // A method that only fails here may give something in a class of somebody else.
        (all.len() <= MANY && !all.iter().any(|p| p.contains("NoReturn"))).then_some(all)
    }
}

/// Whether a default says what else can be given: `3` does, `()` and `None` don't.
fn says_its_type(e: &Expr) -> bool {
    match e {
        Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::BooleanLiteral(_) | Expr::BytesLiteral(_) | Expr::FString(_) => true,
        Expr::UnaryOp(u) => says_its_type(&u.operand),
        _ => false,
    }
}

fn is_test(s: &Source) -> bool {
    text::disk_path(s.db, s.file).and_then(|p| p.file_stem()).is_some_and(|n| n.starts_with("test") || n.ends_with("_test") || n == "conftest")
}

struct Functions<'a>(Vec<(&'a ast::StmtFunctionDef, Option<&'a ast::StmtClassDef>)>, Vec<&'a ast::StmtClassDef>);

impl<'a> SourceOrderVisitor<'a> for Functions<'a> {
    fn visit_stmt(&mut self, s: &'a Stmt) {
        match s {
            Stmt::ClassDef(c) => {
                self.1.push(c);
                self.visit_body(&c.body);
                self.1.pop();
            }
            Stmt::FunctionDef(f) => {
                let class = self.1.last().copied().filter(|c| c.body.iter().any(|b| b.range() == f.range()));
                self.0.push((f, class));
                self.visit_body(&f.body);
            }
            s => ruff_python_ast::visitor::source_order::walk_stmt(self, s),
        }
    }
}

/// `semadex run annotate [PATH..]`.
pub fn run(db: &ProjectDatabase, args: &[&str], cwd: &SystemPath) -> Result<(bool, String, Value, Option<Change>), String> {
    if let Some(a) = args.iter().find(|a| a.starts_with('-') && **a != "--apply") {
        return Err(format!("`{a}` is not known here: [PATH..] [--apply]"));
    }
    let paths: Vec<SystemPathBuf> = args.iter().filter(|a| !a.starts_with('-')).map(|a| SystemPath::absolute(a, cwd)).collect();
    if let Some(p) = paths.iter().find(|p| !p.as_std_path().exists()) {
        return Err(format!("{p} does not exist"));
    }
    let is_asked = |f: &File| text::disk_path(db, *f).is_some_and(|p| moving::is_python(p) && if paths.is_empty() { !is_test(&Source::new(db, *f)) } else { paths.iter().any(|a| p.starts_with(a)) });
    let mut files: Vec<File> = db.project_files().filter(is_asked).collect();
    files.sort_by_key(|f| text::disk_path(db, *f).map(SystemPath::to_path_buf));
    let given = given(db, db.project_files().collect());
    let names = Names::new(db);
    let found = in_each(db, files.clone(), |db, file| {
        let s = Source::new(db, file);
        let mut all = Functions(vec![], vec![]);
        walk_body(&mut all, s.body());
        let mut one = OneFile { db, s: &s, w: Writer::new(&s, &names), given: &given, edits: vec![], done: vec![], left: vec![] };
        for (f, class) in all.0 {
            one.function(f, class);
        }
        let at = |r: &TextRange| s.place(r.start());
        let done: Vec<(String, String)> = one.done.iter().map(|(r, t)| (at(r), t.clone())).collect();
        let left: Vec<(String, String)> = one.left.iter().map(|(r, t)| (at(r), t.clone())).collect();
        let edits = if one.edits.is_empty() { vec![] } else { relocate::with_order(&s, one.all()) };
        (edits, done, left)
    });
    let applies = args.contains(&"--apply");
    let (mut change, mut done, mut left) = (Change::default(), vec![], vec![]);
    for (file, (edits, now, open)) in files.iter().zip(found) {
        change.add(db, *file, edits);
        done.extend(now);
        left.extend(open);
    }
    let shown = |all: &[(String, String)], many: usize| {
        let mut out: String = all.iter().take(many).map(|(at, t)| format!("  {at} {t}\n")).collect();
        if all.len() > many {
            out += &format!("  and {} more\n", all.len() - many);
        }
        out
    };
    let functions = |n: usize| if n == 1 { "1 function".to_string() } else { format!("{n} functions") };
    let mut out = match done.len() {
        0 => "No types to write that are known for sure.\n".to_string(),
        n if applies => format!("Types written to {}:\n{}", functions(n), shown(&done, 30)),
        n => format!("{} can have their types written out; add --apply to write them:\n{}", functions(n), shown(&done, 100)),
    };
    if !left.is_empty() {
        out += &format!("Left open in {}, because no type is known for sure:\n{}", functions(left.len()), shown(&left, 20));
    }
    let list = |all: &[(String, String)]| all.iter().map(|(at, t)| json!({"at": at, "text": t})).collect::<Vec<_>>();
    let data = json!({"written": list(&done), "open": list(&left), "applied": applies});
    Ok((true, out, data, applies.then_some(change)))
}
