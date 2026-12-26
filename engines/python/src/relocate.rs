//! Moves functions, classes and variables of a module to another module.

use crate::actions::Offer;
use crate::imports::{self, Edits, Moved, ProjectFiles, Source, absolute, is_shared, last, package_of, written};
use crate::moving::{self, Change, is_init, module_at};
use crate::scopes::{self, Free};
use crate::{cycles, lint, text};
use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_python_stdlib::builtins::is_python_builtin;
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashSet;
use ty_project::{Db as _, ProjectDatabase};

pub const WHAT: &str = "move";

/// The name that a top-level statement defines, if it defines just one.
fn defined(s: &Stmt) -> Option<(&str, TextRange)> {
    match s {
        Stmt::FunctionDef(f) => Some((f.name.as_str(), f.name.range())),
        Stmt::ClassDef(c) => Some((c.name.as_str(), c.name.range())),
        Stmt::Assign(a) => match a.targets.as_slice() {
            [Expr::Name(n)] => Some((n.id.as_str(), n.range())),
            _ => None,
        },
        Stmt::AnnAssign(a) if a.value.is_some() => a.target.as_name_expr().map(|n| (n.id.as_str(), n.range())),
        Stmt::TypeAlias(t) => t.name.as_name_expr().map(|n| (n.id.as_str(), n.range())),
        _ => None,
    }
}

/// The definitions whose names are selected, by their place in the module.
fn selected(body: &[Stmt], range: TextRange) -> Vec<usize> {
    let is_chosen = |s: &Stmt| defined(s).is_some_and(|(n, at)| (range.contains_range(at) || at.contains_range(range)) && !n.starts_with("__"));
    let names: FxHashSet<&str> = body.iter().filter(|s| is_chosen(s)).filter_map(|s| Some(defined(s)?.0)).collect();
    // Overloads and conditions for one name stay together.
    (0..body.len()).filter(|i| defined(&body[*i]).is_some_and(|(n, _)| names.contains(n))).collect()
}

fn names<'b>(body: &'b [Stmt], chosen: &[usize]) -> Vec<&'b str> {
    let mut all: Vec<&str> = chosen.iter().filter_map(|i| Some(defined(&body[*i])?.0)).collect();
    all.dedup();
    all
}

pub fn offer(db: &ProjectDatabase, file: File, range: TextRange) -> Option<Offer> {
    let path = text::disk_path(db, file).filter(|p| p.extension() == Some("py"))?;
    let s = Source::new(db, file);
    let chosen = selected(s.body(), range);
    let names = names(s.body(), &chosen);
    let first = names.first()?;
    let list: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    let mut stem = snake(first);
    if path.file_stem() == Some(stem.as_str()) {
        stem.push_str("_2");
    }
    Some(Offer {
        what: WHAT,
        title: format!("Move {} to another module, a file or a name like `shop.cart`", list.join(", ")),
        kind: "refactor.move",
        new_name: Some(format!("{stem}.py")),
        refused: None,
    })
}

/// `ShoppingCart` as `shopping_cart`.
pub fn snake(name: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = name.trim_matches('_').chars().collect();
    for (i, c) in chars.iter().enumerate() {
        let is_start = c.is_uppercase() && i > 0 && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit() || chars.get(i + 1).is_some_and(|n| n.is_lowercase()));
        if is_start && !out.ends_with('_') {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// Where the agent wants it: `basket.py` beside the file, `shop/basket.py` from the project's folder, or `shop.basket`.
fn target(db: &ProjectDatabase, roots: &[SystemPathBuf], from: &SystemPath, to: &str) -> Result<SystemPathBuf, String> {
    let root = db.project().root(db);
    if to.is_empty() {
        return Err("give the module to move to, such as `--name shop/basket.py`".to_string());
    }
    if to.ends_with(".py") || to.contains('/') {
        if !to.ends_with(".py") {
            return Err(format!("{to} is not a Python file; it has to end in .py"));
        }
        let to = SystemPath::new(to);
        return Ok(match to.parent() {
            Some(p) if !p.as_str().is_empty() => root.join(to),
            _ => from.parent().unwrap_or(root).join(to),
        });
    }
    let relative = to.replace('.', "/");
    let found = roots.iter().flat_map(|r| [r.join(format!("{relative}.py")), r.join(&relative).join("__init__.py")]).find(|p| p.as_std_path().is_file());
    // A new module goes where the rest of its package is, or else beside the file's own package.
    let first = relative.split('/').next().unwrap_or("");
    let home = || roots.iter().find(|r| r.join(first).as_std_path().is_dir()).or_else(|| roots.iter().find(|r| from.starts_with(r)));
    found.or_else(|| Some(home()?.join(format!("{relative}.py")))).ok_or_else(|| format!("there is no place for the module {to}"))
}

/// One name that an `import` binds.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Import {
    /// `a.b` for `import a.b`, and for `from a.b import c`.
    module: String,
    /// None for `import a.b`.
    name: Option<String>,
    alias: Option<String>,
    is_relative: bool,
    /// Under `if TYPE_CHECKING:`.
    for_types: bool,
    /// The statement, and which of its names.
    range: TextRange,
    n: usize,
}

impl Import {
    fn bound(&self) -> &str {
        self.alias.as_deref().unwrap_or(match &self.name {
            Some(n) => n,
            None => self.module.split('.').next().unwrap_or(""),
        })
    }

    fn is_same(&self, o: &Import) -> bool {
        self.module == o.module && self.name == o.name && self.bound() == o.bound()
    }

    fn line(&self, package: &str) -> String {
        let alias = self.alias.as_ref().map(|a| format!(" as {a}")).unwrap_or_default();
        match &self.name {
            Some(n) => format!("from {} import {n}{alias}", written(self.is_relative, &self.module, package)),
            None => format!("import {}{alias}", self.module),
        }
    }
}

fn is_type_checking(s: &Stmt) -> Option<&ast::StmtIf> {
    let Stmt::If(i) = s else { return None };
    let is_it = match &*i.test {
        Expr::Name(n) => n.id == "TYPE_CHECKING",
        Expr::Attribute(a) => a.attr.as_str() == "TYPE_CHECKING",
        _ => false,
    };
    (is_it && i.elif_else_clauses.is_empty()).then_some(i)
}

/// The imports at the top level, and those for type checkers.
fn imports_of(body: &[Stmt], package: &str) -> Vec<Import> {
    let mut out = Vec::new();
    let mut add = |s: &Stmt, for_types: bool| match s {
        Stmt::Import(i) => {
            for (n, a) in i.names.iter().enumerate() {
                let alias = a.asname.as_ref().map(|n| n.to_string());
                out.push(Import { module: a.name.to_string(), name: None, alias, is_relative: false, for_types, range: i.range(), n });
            }
        }
        Stmt::ImportFrom(i) => {
            let Some(module) = absolute(i.level, i.module.as_ref().map(|m| m.as_str()), package) else { return };
            for (n, a) in i.names.iter().enumerate() {
                let (name, alias) = (Some(a.name.to_string()), a.asname.as_ref().map(|n| n.to_string()));
                out.push(Import { module: module.clone(), name, alias, is_relative: i.level > 0, for_types, range: i.range(), n });
            }
        }
        _ => {}
    };
    for s in body {
        add(s, false);
        if let Some(i) = is_type_checking(s) {
            i.body.iter().for_each(|s| add(s, true));
        }
    }
    out
}

fn is_future(i: &Import) -> bool {
    i.module == "__future__"
}

/// The definition with its decorators and the comments right above it, in whole lines.
pub fn lines_of(s: &Source, stmt: &Stmt, before: Option<&Stmt>) -> Result<TextRange, String> {
    let (mut start, end) = (s.line_start(stmt.start()), s.line_end(stmt.end()));
    let rest = s.str(TextRange::new(stmt.end(), end)).trim();
    if start != stmt.start() || !(rest.is_empty() || rest.starts_with('#')) {
        return Err(format!("{}: there is more than one statement on the line", s.place(stmt.start())));
    }
    let floor = before.map_or(TextSize::new(0), |b| s.line_end(b.end()));
    while start > floor {
        let above = s.line_start(start - TextSize::new(1));
        // The first comment of a file is about the file.
        if above < floor || !s.str(TextRange::new(above, start)).starts_with('#') || above == TextSize::new(0) {
            break;
        }
        start = above;
    }
    Ok(TextRange::new(start, end))
}

pub fn done(db: &ProjectDatabase, file: File, range: TextRange, to: &str) -> Result<Change, String> {
    match moved(db, file, range, to, false) {
        // What only annotations name can be imported for type checkers alone.
        Err(e) if e.contains(cycles::CIRCULAR) => moved(db, file, range, to, true).map_err(|_| e),
        r => r,
    }
}

fn moved(db: &ProjectDatabase, file: File, range: TextRange, to: &str, types_apart: bool) -> Result<Change, String> {
    let from_path = text::disk_path(db, file).ok_or("not a file on the disk")?;
    let roots = moving::roots(db, file);
    let to_path = target(db, &roots, from_path, to)?;
    let from = module_at(&roots, from_path).ok_or_else(|| format!("Python can't import {from_path} by a name"))?;
    let into = module_at(&roots, &to_path).ok_or_else(|| format!("Python can't import {to_path} by a name"))?;
    if to_path.file_name() == Some("__main__.py") {
        return Err(format!("{to_path} runs when something is imported from it"));
    }
    if from == into {
        return Err(format!("it is in {from} already"));
    }
    let s = Source::new(db, file);
    let body = s.body();
    let chosen = selected(body, range);
    let names = names(body, &chosen);
    if names.is_empty() {
        return Err("no definition is selected".to_string());
    }
    let stays: Vec<&Stmt> = (0..body.len()).filter(|i| !chosen.contains(i)).map(|i| &body[i]).collect();
    let goes: Vec<Stmt> = chosen.iter().map(|i| body[*i].clone()).collect();
    let (old_package, new_package) = (package_of(&from, is_init(from_path)), package_of(&into, is_init(&to_path)));
    refuse_what_depends_on_its_place(&s, &goes, &stays, &names)?;

    let exists = system_path_to_file(db, &to_path).ok();
    let there = exists.map(|f| Source::new(db, f));
    let there_body = there.as_ref().map_or(&[][..], |t| t.body());
    let there_bound: Vec<(String, TextRange)> = scopes::bound(there_body);
    let there_imports = imports_of(there_body, new_package);
    let place_there = |at: TextRange| there.as_ref().map_or(String::new(), |t| t.place(at.start()));
    for n in &names {
        let is_itself = |at: TextRange| there_imports.iter().any(|i| i.range.contains_range(at) && i.module == from && i.name.as_deref() == Some(n) && i.alias.is_none());
        if let Some((_, at)) = there_bound.iter().find(|(b, at)| b == n && !is_itself(*at)) {
            return Err(format!("{} has a `{n}` already", place_there(*at)));
        }
    }

    // What the code needs where it goes.
    let own_imports = imports_of(body, old_package);
    let own_bound: FxHashSet<String> = scopes::bound(body).into_iter().map(|(n, _)| n).collect();
    let mut needs: Vec<Import> = Vec::new();
    let mut taken_along: Vec<Import> = Vec::new();
    let frees = scopes::free(&goes, s.text.as_str());
    let is_own_package = |i: &Import| i.module.split('.').next() == from.split('.').next();
    let own_style_is_relative = own_imports.iter().any(|i| i.is_relative) || !own_imports.iter().any(is_own_package);
    for f in unique(&frees) {
        let n = f.name.as_str();
        if !own_bound.contains(n) {
            if is_python_builtin(n, 14, false) || matches!(n, "__name__" | "__doc__" | "__builtins__") {
                if let Some((_, at)) = there_bound.iter().find(|(b, _)| b == n) {
                    return Err(format!("{} gives `{n}` another meaning", place_there(*at)));
                }
                continue;
            }
            return Err(match own_imports.iter().find(|i| i.name.as_deref() == Some("*")) {
                Some(i) => format!("{}: `{n}` may come from `{}`; import it by its name first", s.place(f.range.start()), s.str(i.range)),
                None => format!("{}: `{n}` is not defined", s.place(f.range.start())),
            });
        }
        let imported: Vec<&Import> = own_imports.iter().filter(|i| i.bound() == n).collect();
        let is_only_imported = scopes::bound(body).iter().filter(|(b, _)| b == n).count() == imported.len();
        let wanted: Vec<Import> = if !imported.is_empty() && is_only_imported {
            taken_along.extend(imported.iter().map(|i| (*i).clone()));
            imported.into_iter().cloned().collect()
        } else {
            if scopes::declared_outside(body).iter().any(|(g, _)| g == n) {
                return Err(format!("{}: `{n}` gets other values while the program runs, and a copy in {into} would not follow", s.place(f.range.start())));
            }
            let is_relative = own_style_is_relative;
            let for_types = body.iter().filter(|b| scopes::bound(std::slice::from_ref(b)).iter().any(|(x, _)| x == n)).all(|b| is_type_checking(b).is_some());
            vec![Import { module: from.clone(), name: Some(n.to_string()), alias: None, is_relative, for_types, range: TextRange::default(), n: 0 }]
        };
        for mut w in wanted {
            // `from basket import f`, on the way into `basket`.
            if w.module == into && w.name.is_some() {
                if w.alias.is_some() {
                    return Err(format!("{}: `{n}` has another name in {into}", s.place(f.range.start())));
                }
                continue;
            }
            // Where only a checker can see it, code that runs needs an import of its own.
            let is_there = there_imports.iter().any(|i| i.is_same(&w) && (!i.for_types || w.for_types));
            if is_there {
                continue;
            }
            let is_taken = |(b, at): &&(String, TextRange)| {
                let is_alike = there_imports.iter().any(|i| i.range.contains_range(*at) && i.bound() == n && (i.is_same(&w) || i.name.is_none() && w.name.is_none() && i.alias.is_none() && w.alias.is_none()));
                b == n && !is_alike
            };
            if let Some((_, at)) = there_bound.iter().find(is_taken) {
                return Err(format!("{} means something else by `{n}`", place_there(*at)));
            }
            let has_late_annotations = own_imports.iter().any(|i| is_future(i) && i.name.as_deref() == Some("annotations"));
            if types_apart && has_late_annotations && frees.iter().all(|f| f.name != n || f.is_type) {
                w.for_types = true;
            }
            w.is_relative &= w.module.split('.').next() == into.split('.').next();
            needs.push(w);
        }
    }

    // What its old module and others do.
    let mut moved = Moved::default();
    for n in &names {
        moved.symbols.insert((from.clone(), n.to_string()), (into.clone(), n.to_string()));
    }
    let still_named = still_named(db, &s, &from, &stays, &names);
    moved.keeps_strings = names.iter().all(|n| still_named.iter().any(|(k, _)| k == n));
    let mut change = Change::default();
    let mut regions: Vec<TextRange> = Vec::new();
    for i in &chosen {
        regions.push(lines_of(&s, &body[*i], i.checked_sub(1).map(|b| &body[b]))?);
    }

    // The code itself, with what is written relative to its place.
    let inside = imports::rewrite(&s, &moved, &from, &into, is_init(from_path), is_init(&to_path))?;
    let mut code = String::new();
    for (n, region) in regions.iter().enumerate() {
        let own: Edits = inside.iter().filter(|(r, _)| region.contains_range(*r)).map(|(r, t)| (*r - region.start(), t.clone())).collect();
        if n > 0 {
            let apart = s.str(TextRange::new(regions[n - 1].end(), region.start()));
            let is_close = apart.trim().is_empty() && !apart.contains("\n\n");
            code.push_str(if is_close { apart } else { "\n\n" });
        }
        code.push_str(cycles::apply(s.str(*region), &sorted(own)).trim_end());
        code.push('\n');
    }

    // Its old module.
    let is_outside = |r: &TextRange| !regions.iter().any(|g| g.contains_range(*r));
    let mut edits: Edits = imports::rewrite(&s, &moved, &from, &from, is_init(from_path), is_init(from_path))?.into_iter().filter(|(r, _)| is_outside(r)).collect();
    edits.extend(regions.iter().map(|r| (without_gap(&s, *r), String::new())));
    let unused = unused_now(&s, &from, &stays, &taken_along);
    edits.extend(unused);
    if !still_named.is_empty() {
        let is_relative = own_style_is_relative && from.split('.').next() == into.split('.').next();
        let list: Vec<&str> = still_named.iter().map(|(n, _)| *n).collect();
        let is_only_passed_on = still_named.iter().all(|(_, is_used)| !is_used) && !is_init(from_path);
        let line = format!("from {} import {}{}", written(is_relative, &into, old_package), list.join(", "), if is_only_passed_on { "  # noqa: F401" } else { "" });
        edits.push(imports::add_imports(&s, &[line]));
    }
    let left = cycles::apply(s.text.as_str(), &sorted(edits));
    let left = if s.text.as_str().starts_with('\n') { left } else { left.trim_start_matches('\n').to_string() };
    let left = if is_sorted(from_path, s.text.as_str()) { lint::sort_imports(from_path.as_std_path(), left) } else { left };
    change.edits.insert(from_path.to_path_buf(), (file, whole(&s, left)));

    // Its new module.
    let needs_future = own_imports.iter().find(|i| is_future(i) && i.name.as_deref() == Some("annotations")).cloned();
    let needs_future = needs_future.filter(|f| frees.iter().any(|f| f.is_type) && !there_imports.iter().any(|i| i.is_same(f)));
    match (&there, exists) {
        (Some(t), Some(to_file)) => {
            let edits = imports::rewrite(t, &moved, &into, &into, is_init(&to_path), is_init(&to_path))?;
            let at = place_in(t, &names, &goes, s.text.as_str())?;
            let new = joined(t, edits, at, &code, &needs, needs_future.as_ref(), new_package);
            let new = if is_sorted(&to_path, t.text.as_str()) { lint::sort_imports(to_path.as_std_path(), new) } else { new };
            change.edits.insert(to_path.clone(), (to_file, whole(t, new)));
        }
        _ => {
            let new = new_module(&code, &needs, needs_future.as_ref(), new_package);
            change.created.insert(to_path.clone(), lint::sort_imports(to_path.as_std_path(), new));
        }
    }

    let others: Vec<File> = db.project_files().filter(|f| *f != file && Some(*f) != exists).collect();
    let found = imports::in_each(db, others, |db, f| {
        let nothing = Ok((f, vec![]));
        let Some(path) = text::disk_path(db, f) else { return nothing };
        if !imports::concerns(source_text(db, f).as_str(), &moved) {
            return nothing;
        }
        let name = module_at(&roots, path).unwrap_or_else(|| path.file_stem().unwrap_or("").to_string());
        let edits = salsa::attach(db, || imports::rewrite(&Source::new(db, f), &moved, &name, &name, is_init(path), is_init(path)))?;
        Ok::<_, String>((f, edits))
    });
    for f in found {
        let (f, edits) = f?;
        change.add(db, f, edits);
    }
    let name = |p: &SystemPath| module_at(&roots, p);
    if let Some(why) = cycles::new_failure(db, &change, &name, &name) {
        return Err(why);
    }
    if !moved.keeps_strings {
        moving::settings(db, &moved, &[], &mut change);
    }
    moving::packages(&[(from_path.to_path_buf(), to_path)], &roots, &mut change);
    Ok(change)
}

/// Imports that give a module the names that another one has at its top.
pub fn bring(from: (&Source, &str, bool), to: (&Source, &str, bool), names: &[&str]) -> Result<Edits, String> {
    let ((s, module, s_init), (t, into, t_init)) = (from, to);
    let imports = imports_of(s.body(), package_of(module, s_init));
    let package = package_of(into, t_init);
    let there = imports_of(t.body(), package);
    let bound = scopes::bound(t.body());
    let mut needs: Vec<Import> = Vec::new();
    for n in names {
        let own: Vec<&Import> = imports.iter().filter(|i| i.bound() == *n).collect();
        let is_relative = imports.iter().any(|i| i.is_relative);
        let wanted = match own.as_slice() {
            [] => Import { module: module.to_string(), name: Some(n.to_string()), alias: None, is_relative, for_types: false, range: TextRange::default(), n: 0 },
            [one] => (*one).clone(),
            _ => return Err(format!("`{n}` is imported more than once in {module}")),
        };
        if wanted.module == into && wanted.name.as_deref() == Some(n) || there.iter().any(|i| i.is_same(&wanted) && (!i.for_types || wanted.for_types)) {
            continue;
        }
        if let Some((_, at)) = bound.iter().find(|(b, _)| b == n) {
            return Err(format!("{} means something else by `{n}`", t.place(at.start())));
        }
        if wanted.for_types && !there.iter().any(|i| is_future(i) && i.name.as_deref() == Some("annotations")) {
            return Err(format!("`{n}` is only imported for type checkers in {module}, and annotations in {into} are read while it loads"));
        }
        needs.push(wanted);
    }
    Ok(with_imports(t, &needs, package))
}

fn unique(frees: &[Free]) -> Vec<&Free> {
    let mut seen = FxHashSet::default();
    frees.iter().filter(|f| seen.insert(f.name.as_str())).collect()
}

pub fn sorted(mut edits: Edits) -> Edits {
    edits.sort_by_key(|(r, _)| (r.start(), r.end()));
    edits
}

/// Edits that bring in imports, with these in order where they were in order before.
pub fn with_order(s: &Source, edits: Edits) -> Edits {
    let old = s.text.as_str();
    let Some(path) = text::disk_path(s.db, s.file).filter(|p| is_sorted(p, old)) else { return edits };
    let new = cycles::apply(old, &sorted(edits.clone()));
    let now = lint::sort_imports(path.as_std_path(), new.clone());
    if now == new { edits } else { whole(s, now) }
}

fn whole(s: &Source, now: String) -> Edits {
    vec![(TextRange::new(TextSize::new(0), text::size(s.text.as_str().len())), now)]
}

fn is_sorted(path: &SystemPath, code: &str) -> bool {
    lint::sort_imports(path.as_std_path(), code.to_string()) == code
}

fn refuse_what_depends_on_its_place(s: &Source, goes: &[Stmt], stays: &[&Stmt], names: &[&str]) -> Result<(), String> {
    if let Some((n, at)) = scopes::declared_outside(goes).first().filter(|(n, _)| !names.contains(&n.as_str())) {
        return Err(format!("{}: it changes `{n}` of its module; move that too", s.place(at.start())));
    }
    for f in stays {
        let body = std::slice::from_ref(*f);
        if let Some((n, at)) = scopes::declared_outside(body).iter().chain(&scopes::bound(body)).find(|(n, _)| names.contains(&n.as_str())) {
            return Err(format!("{}: `{n}` gets another value here, which its new module would not see", s.place(at.start())));
        }
    }
    let of_place = ["__file__", "__path__", "__package__", "__spec__", "__loader__", "globals"];
    match scopes::free(goes, s.text.as_str()).iter().find(|f| of_place.contains(&f.name.as_str())) {
        Some(f) => Err(format!("{}: `{}` would mean something else in another file", s.place(f.range.start()), f.name)),
        None => Ok(()),
    }
}

/// Names that the old module still has to have, and whether its own code uses them.
fn still_named<'n>(db: &ProjectDatabase, s: &Source, from: &str, stays: &[&Stmt], names: &[&'n str]) -> Vec<(&'n str, bool)> {
    let rest: Vec<Stmt> = stays.iter().map(|s| (*s).clone()).collect();
    let used: FxHashSet<String> = scopes::read(&rest, s.text.as_str()).into_iter().map(|f| f.name).collect();
    let listed: FxHashSet<&str> = rest.iter().flat_map(listed).collect();
    let is_package = text::disk_path(s.db, s.file).is_some_and(is_init);
    let is_starred = || {
        db.project_files().any(|f| {
            let t = source_text(db, f);
            t.as_str().lines().any(|l| l.trim_start().starts_with("from ") && l.contains("import *") && l.contains(last(from)))
        })
    };
    // `monkeypatch.setattr(cart, "Cart", …)`.
    let is_patched = |n: &str| {
        db.project_files().filter(|f| *f != s.file).any(|f| {
            let t = source_text(db, f);
            let t = t.as_str();
            t.contains(last(from)) && (t.contains(&format!(", \"{n}\"")) || t.contains(&format!(", '{n}'")))
        })
    };
    let starred = is_starred();
    names.iter().filter_map(|n| {
        let is_used = used.contains(*n) || listed.contains(n);
        (is_used || is_package || starred && !n.starts_with('_') || is_patched(n)).then_some((*n, is_used))
    }).collect()
}

/// The names in `__all__`.
pub fn listed(s: &Stmt) -> Vec<&str> {
    let value = match s {
        Stmt::Assign(a) if matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id == "__all__") => &*a.value,
        Stmt::AugAssign(a) if matches!(&*a.target, Expr::Name(n) if n.id == "__all__") => &*a.value,
        Stmt::AnnAssign(a) if matches!(&*a.target, Expr::Name(n) if n.id == "__all__") => match &a.value {
            Some(v) => v,
            None => return vec![],
        },
        _ => return vec![],
    };
    let items = match value {
        Expr::List(l) => &l.elts,
        Expr::Tuple(l) => &l.elts,
        _ => return vec![],
    };
    items.iter().filter_map(|e| Some(e.as_string_literal_expr()?.value.to_str())).collect()
}

/// The lines and the empty ones that would be left over.
pub fn without_gap(s: &Source, region: TextRange) -> TextRange {
    let all = s.text.as_str();
    let after = &all[region.end().to_usize()..];
    let empty: usize = after.split_inclusive('\n').take_while(|l| l.trim().is_empty()).map(str::len).sum();
    if empty < after.len() {
        return TextRange::new(region.start(), region.end() + text::size(empty));
    }
    let before = all[..region.start().to_usize()].trim_end();
    let start = if before.is_empty() { 0 } else { before.len() + 1 };
    TextRange::new(text::size(start).min(region.start()), text::size(all.len()))
}

/// Imports of the old module that only the moved code used.
fn unused_now(s: &Source, module: &str, stays: &[&Stmt], candidates: &[Import]) -> Edits {
    let rest: Vec<Stmt> = stays.iter().map(|s| (*s).clone()).collect();
    let used: FxHashSet<String> = scopes::read(&rest, s.text.as_str()).into_iter().map(|f| f.name).collect();
    let listed: FxHashSet<&str> = rest.iter().flat_map(listed).collect();
    let is_unused = |i: &Import| {
        let line = s.str(TextRange::new(i.range.start(), s.line_end(i.range.end())));
        !is_future(i) && !used.contains(i.bound()) && !listed.contains(i.bound()) && !line.contains("noqa") && !is_shared(s, module, i.bound())
            // `import f as f` passes it on.
            && (i.alias.is_none() || i.name != i.alias)
    };
    let mut out = Edits::new();
    let mut statements: Vec<TextRange> = candidates.iter().map(|i| i.range).collect();
    statements.sort_by_key(|r| r.start());
    statements.dedup();
    let blocks = s.body().iter().flat_map(|b| std::iter::once(b).chain(is_type_checking(b).into_iter().flat_map(|i| &i.body)));
    let all: Vec<&Stmt> = blocks.collect();
    for range in statements {
        let gone: Vec<usize> = candidates.iter().filter(|i| i.range == range && is_unused(i)).map(|i| i.n).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let names = match all.iter().find(|b| b.range() == range) {
            Some(Stmt::Import(i)) => &i.names,
            Some(Stmt::ImportFrom(i)) => &i.names,
            _ => continue,
        };
        if gone.len() == names.len() {
            out.push(imports::without_statement(s, range));
        } else if !gone.is_empty() {
            out.extend(imports::without_names(names, &gone));
        }
    }
    out
}

/// Where in an existing module the code can stand: the end, or above what needs it while the module loads.
fn place_in(t: &Source, names: &[&str], goes: &[Stmt], text: &str) -> Result<TextSize, String> {
    let body = t.body();
    let reads = |s: &Stmt| scopes::read(std::slice::from_ref(s), t.text.as_str()).into_iter().find(|f| !f.is_late && names.contains(&f.name.as_str()));
    let is_main = |s: &Stmt| matches!(s, Stmt::If(i) if matches!(&*i.test, Expr::Compare(c) if matches!(c.operands.first(), Some(Expr::Name(n)) if n.id == "__name__")));
    let Some(first) = body.iter().position(|s| is_main(s) || reads(s).is_some()) else {
        return Ok(text::size(t.text.as_str().len()));
    };
    let above: FxHashSet<String> = scopes::bound(&body[..first]).into_iter().map(|(n, _)| n).collect();
    let below: FxHashSet<String> = scopes::bound(&body[first..]).into_iter().map(|(n, _)| n).collect();
    if let Some(f) = scopes::free(goes, text).iter().find(|f| !f.is_late && below.contains(&f.name) && !above.contains(&f.name)) {
        return Err(format!("{} needs it before `{}` is defined there", t.place(body[first].start()), f.name));
    }
    Ok(lines_of(t, &body[first], first.checked_sub(1).map(|b| &body[b]))?.start())
}

fn import_lines(needs: &[Import], package: &str, for_types: bool) -> Vec<String> {
    let mut lines: Vec<String> = needs.iter().filter(|i| i.for_types == for_types).map(|i| i.line(package)).collect();
    let mut seen = FxHashSet::default();
    lines.retain(|l| seen.insert(l.clone()));
    lines
}

fn new_module(code: &str, needs: &[Import], future: Option<&Import>, package: &str) -> String {
    let mut out = String::new();
    if let Some(f) = future {
        out += &format!("{}\n\n", f.line(package));
    }
    let (mut run, types) = (import_lines(needs, package, false), import_lines(needs, package, true));
    if !types.is_empty() && !needs.iter().any(|i| i.bound() == "TYPE_CHECKING") {
        run.push("from typing import TYPE_CHECKING".to_string());
    }
    if !run.is_empty() {
        out += &(run.join("\n") + "\n");
    }
    if !types.is_empty() {
        out += "\nif TYPE_CHECKING:\n";
        types.iter().for_each(|t| out += &format!("    {t}\n"));
    }
    if out.is_empty() { code.to_string() } else { format!("{}\n\n\n{code}", out.trim_end()) }
}

/// An existing module with the code and its imports.
/// New imports for a module: those that run, and those for type checkers.
fn with_imports(t: &Source, needs: &[Import], package: &str) -> Edits {
    let mut edits: Edits = Vec::new();
    let (mut run, types) = (import_lines(needs, package, false), import_lines(needs, package, true));
    let block = t.body().iter().find_map(is_type_checking);
    if !types.is_empty() {
        match block {
            Some(b) => {
                let first = b.body[0].start();
                let indent = t.str(TextRange::new(t.line_start(first), first));
                let lines: String = types.iter().map(|l| format!("{l}\n{indent}")).collect();
                edits.push((TextRange::empty(first), lines));
            }
            None => {
                let has = scopes::bound(t.body()).iter().any(|(n, _)| n == "TYPE_CHECKING") || needs.iter().any(|i| i.bound() == "TYPE_CHECKING");
                if !has {
                    run.push("from typing import TYPE_CHECKING".to_string());
                }
            }
        }
    }
    let mut lines = run.join("\n");
    if !types.is_empty() && block.is_none() {
        lines += "\n\nif TYPE_CHECKING:";
        types.iter().for_each(|l| lines += &format!("\n    {l}"));
        lines += "\n";
    }
    if !lines.is_empty() {
        edits.push(imports::add_imports(t, &[lines]));
    }
    edits
}

fn joined(t: &Source, mut edits: Edits, at: TextSize, code: &str, needs: &[Import], future: Option<&Import>, package: &str) -> String {
    let all = t.text.as_str();
    edits.extend(with_imports(t, needs, package));
    if let Some(f) = future {
        let first = t.body().iter().position(|s| !imports::is_docstring(s)).unwrap_or(t.body().len());
        let line = f.line(package);
        edits.push(match (first.checked_sub(1).map(|i| &t.body()[i]), t.body().get(first)) {
            (Some(doc), _) => (TextRange::empty(t.line_end(doc.end())), format!("\n{line}\n")),
            (None, Some(s)) => (TextRange::empty(t.line_start(s.start())), format!("{line}\n\n")),
            (None, None) => (TextRange::empty(TextSize::new(0)), format!("{line}\n\n")),
        });
    }
    let is_end = at.to_usize() == all.len();
    let text = if is_end {
        let gap = if all.trim().is_empty() || all.ends_with("\n\n\n") { "" } else if all.ends_with('\n') { "\n\n" } else { "\n\n\n" };
        format!("{gap}{code}")
    } else {
        format!("{code}\n\n")
    };
    edits.push((TextRange::empty(at), text));
    // Imports go first where both are at the same place.
    cycles::apply(all, &sorted(edits))
}

/// A name that a file wants to have: its module, itself, and whether only for type checkers.
pub type Wanted = (String, String, bool);

/// Imports of names, in the way that the file writes its own.
pub fn import_names(t: &Source, into: &str, is_init: bool, names: &[Wanted]) -> Edits {
    let package = package_of(into, is_init);
    let top = |module: &str| module.split('.').next().unwrap_or("").to_string();
    let is_relative = imports_of(t.body(), package).iter().any(|i| i.is_relative);
    let there = imports_of(t.body(), package);
    let mut edits: Edits = Vec::new();
    let mut needs: Vec<Import> = Vec::new();
    for (module, name, for_types) in names {
        // Behind the last name of a statement that imports from there already.
        let last = there.iter().rfind(|i| i.module == *module && i.for_types == *for_types && i.name.as_deref().is_some_and(|n| n != "*"));
        let alias = last.and_then(|l| t.body().iter().chain(t.body().iter().filter_map(is_type_checking).flat_map(|i| &i.body)).find_map(|b| b.as_import_from_stmt().filter(|i| i.range() == l.range)?.names.last()));
        if let Some(a) = alias {
            edits.push((TextRange::empty(a.end()), format!(", {name}")));
            continue;
        }
        needs.push(Import {
            is_relative: is_relative && !package.is_empty() && top(module) == top(package),
            module: module.clone(),
            name: Some(name.clone()),
            alias: None,
            for_types: *for_types,
            range: TextRange::default(),
            n: 0,
        });
    }
    edits.extend(with_imports(t, &needs, package));
    // Several names behind the same one.
    crate::turn::merged(edits)
}
