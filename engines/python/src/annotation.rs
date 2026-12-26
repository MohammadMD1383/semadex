//! Writes types into a file: with the names that it has, and imports for those that it lacks.

use crate::imports::{Edits, ProjectFiles, Source};
use crate::names::Names;
use crate::{certain, members, relocate, scopes, text};
use ruff_python_ast::{self as ast, AnyNodeRef, PythonVersion, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use rustc_hash::FxHashMap;
use ty_project::SemanticDb as _;
use ty_python_semantic::types::written::Written;

/// Names of `typing` that `collections.abc` has as well.
const ABSTRACT: &[&str] = &[
    "Callable", "Iterator", "Iterable", "Generator", "AsyncIterator", "AsyncIterable", "AsyncGenerator", "Mapping", "MutableMapping", "Sequence",
    "MutableSequence", "MutableSet", "Coroutine", "Awaitable", "Collection", "Container", "Hashable", "Sized", "Reversible", "KeysView",
    "ValuesView", "ItemsView", "MappingView",
];

/// What takes a type in brackets only from Python 3.9 on, and its name in `typing` before.
const OLD: &[(&str, &str)] = &[("list", "List"), ("dict", "Dict"), ("set", "Set"), ("frozenset", "FrozenSet"), ("tuple", "Tuple"), ("type", "Type")];

pub struct Writer<'a, 'db> {
    s: &'a Source<'db>,
    names: &'a Names,
    module: String,
    is_init: bool,
    version: PythonVersion,
    /// Nothing looks at annotations while the module loads.
    waits: bool,
    bound: FxHashMap<String, TextRange>,
    wanted: Vec<relocate::Wanted>,
}

/// Where a type is written.
#[derive(Clone, Copy)]
pub struct Spot {
    pub at: TextSize,
    /// Whether something may read the annotations while the program runs, such as a decorator.
    pub is_read: bool,
}

impl<'a, 'db> Writer<'a, 'db> {
    pub fn new(s: &'a Source<'db>, names: &'a Names) -> Self {
        let (module, is_init) = members::module(s.db, s);
        let version = s.db.program_file(s.file).program(s.db).resolver_environment(s.db).python_version(s.db);
        let bound = scopes::bound(s.body()).into_iter().rev().collect();
        Self { s, names, module, is_init, version, waits: certain::annotations_wait(s.db, s.file), bound, wanted: vec![] }
    }

    /// The imports that the types written so far need.
    pub fn imports(&self) -> Edits {
        if self.wanted.is_empty() { vec![] } else { relocate::import_names(self.s, &self.module, self.is_init, &self.wanted) }
    }

    /// The type as text. None if something in it can't be named here.
    pub fn text(&mut self, parts: &Written, spot: Spot) -> Option<String> {
        let before = self.wanted.len();
        let out = self.try_text(parts, spot);
        if out.is_none() {
            self.wanted.truncate(before);
        }
        out
    }

    fn try_text(&mut self, parts: &Written, spot: Spot) -> Option<String> {
        let mut quote = false;
        let mut all = Vec::new();
        for part in parts {
            let before = (self.wanted.len(), quote);
            let full = self.part(part, spot, &mut quote);
            all.push(match (full, part.split_once('[')) {
                (Some(text), _) => text,
                // What is inside can't be named, as in `TextIOWrapper[_WrappedBuffer]`.
                (None, Some((head, _))) => {
                    self.wanted.truncate(before.0);
                    quote = before.1;
                    self.part(head, spot, &mut quote)?
                }
                _ => return None,
            });
        }
        let is_old = self.version < PythonVersion::PY310 && !self.waits && !quote;
        let mut inner = false;
        if is_old && all.iter().any(|p| p.contains(" | ")) {
            // `Union` would have to be written in each place inside.
            (quote, inner) = (true, true);
        }
        let text = match all.as_slice() {
            [] => return None,
            [one] => one.clone(),
            _ if !is_old || inner => all.join(" | "),
            [one, none] if none == "None" => format!("{}[{one}]", self.special("Optional")?),
            _ => format!("{}[{}]", self.special("Union")?, all.join(", ")),
        };
        // `|` in quotes is for type checkers only, which is fine unless somebody evaluates it.
        if quote && spot.is_read {
            return None;
        }
        Some(if quote && !self.waits { format!("\"{text}\"") } else { text })
    }

    /// A name of another module that the code needs while it runs.
    pub fn needed(&mut self, module: &str, name: &str) -> Option<String> {
        if module == self.module { self.bound.contains_key(name).then(|| name.to_string()) } else { self.imported(module, name, true) }
    }

    fn special(&mut self, name: &str) -> Option<String> {
        self.imported("typing", name, true)
    }

    fn part(&mut self, part: &str, spot: Spot, quote: &mut bool) -> Option<String> {
        let (mut out, mut rest) = (String::new(), part);
        while let Some((before, after)) = rest.split_once('\u{1}') {
            out.push_str(before);
            let (full, tail) = after.split_once('\u{3}')?;
            let (module, path) = full.split_once('\u{2}')?;
            out.push_str(&self.name(module, path, tail.starts_with('['), spot, quote)?);
            rest = tail;
        }
        Some(out + rest)
    }

    fn name(&mut self, module: &str, path: &str, is_generic: bool, spot: Spot, quote: &mut bool) -> Option<String> {
        let top = path.split('.').next().unwrap_or(path);
        if module == "builtins" {
            let old = OLD.iter().find(|(n, _)| *n == path).filter(|_| is_generic && self.version < PythonVersion::PY39 && !self.waits);
            return match old {
                Some((_, old)) => self.special(old),
                None => (!self.bound.contains_key(top) && !path.starts_with('_')).then(|| path.to_string()),
            };
        }
        if module.is_empty() || module == self.module {
            // The class has to be there when the function is made.
            let at = self.bound.get(top)?;
            *quote |= at.start() >= spot.at || self.s.body().iter().any(|b| matches!(b, Stmt::ClassDef(c) if c.name.range() == *at && c.range().contains(spot.at)));
            return Some(path.to_string());
        }
        if module == "typing" || module == "typing_extensions" {
            if path == "Self" && self.version < PythonVersion::PY311 {
                // The class itself says less, but nothing wrong.
                let class = self.class_around(spot.at)?;
                *quote = true;
                return Some(class);
            }
            if ABSTRACT.contains(&path) && self.found("typing", path).is_none() && self.version >= PythonVersion::PY39 {
                return self.imported("collections.abc", path, true);
            }
            return self.imported("typing", path, true);
        }
        let first = module.split('.').next()?;
        let is_own = self.is_own(first);
        if top.starts_with('_') && !is_own {
            return None;
        }
        if let Some((text, for_types)) = self.found(module, path) {
            *quote |= for_types;
            return Some(text);
        }
        let public = self.public(module, path, is_own)?;
        if let Some((text, for_types)) = self.found(&public, path) {
            *quote |= for_types;
            return Some(text);
        }
        // An import of its own could load more than the program has, or go round in a circle.
        let is_standard = ruff_python_stdlib::sys::is_known_standard_library(self.version.minor, first);
        if !is_standard {
            if spot.is_read {
                return None;
            }
            *quote = true;
        }
        let name = self.imported(&public, top, is_standard)?;
        Some(format!("{name}{}", &path[top.len()..]))
    }

    fn is_own(&self, top: &str) -> bool {
        self.module.split('.').next() == Some(top) || self.names.file(self.s.db, top).is_some_and(|f| text::disk_path(self.s.db, f).is_some() && self.s.db.project_files().any(|p| p == f))
    }

    fn class_around(&self, at: TextSize) -> Option<String> {
        let class = self.s.body().iter().find_map(|b| b.as_class_def_stmt().filter(|c| c.range().contains(at)))?;
        // Of nested ones, only the outer class has a name here.
        let is_direct = class.body.iter().any(|b| b.is_function_def_stmt() && b.range().contains(at));
        is_direct.then(|| class.name.to_string())
    }

    /// How the file names something that it has imported already, and whether only for type checkers.
    fn found(&self, module: &str, path: &str) -> Option<(String, bool)> {
        let known = self.names.of(self.s.db, self.s.file);
        let (own, is_made) = (module, is_made_by_function(module, path));
        let (top, rest) = path.split_at(path.find('.').unwrap_or(path.len()));
        let is_top = |r: TextRange| self.bound.values().any(|b| r.contains_range(*b) || b.contains_range(r));
        let mut out: Option<(String, bool)> = None;
        for i in known.imports.iter().filter(|i| is_top(i.range)) {
            if is_made && i.from != own && i.module != own {
                continue;
            }
            let text = match &i.item {
                Some(item) if item == top && (i.module == module || self.names.origin(self.s.db, &i.module, item) == format!("{module}.{top}")) => format!("{}{rest}", i.name),
                // `from package import module`.
                Some(item) if format!("{}.{item}", i.module) == module => format!("{}.{path}", i.name),
                None if i.from == module => format!("{}{}.{path}", i.name, i.from.strip_prefix(&i.module).unwrap_or("")),
                _ => continue,
            };
            // One that is there while the program runs, and the shortest of those.
            let rank = |t: &str, for_types: bool| (for_types, t.matches('.').count());
            if out.as_ref().is_none_or(|(o, f)| rank(&text, i.is_for_types) < rank(o, *f)) {
                out = Some((text, i.is_for_types));
            }
        }
        out
    }

    /// The module that offers a class to others.
    fn public(&self, module: &str, path: &str, is_own: bool) -> Option<String> {
        let top = path.split('.').next()?;
        if top.starts_with('_') && !is_own {
            return None;
        }
        let db = self.s.db;
        let is_private = |m: &str| m.split('.').any(|p| p.starts_with('_'));
        if is_own || !is_private(module) && self.names.origin(db, module, top) == format!("{module}.{top}") && !module.contains('.') {
            return Some(module.to_string());
        }
        // `_io` is `io`, `requests.models` offers its classes in `requests`.
        let bare = module.trim_start_matches('_');
        let ends = module.match_indices('.').map(|(i, _)| i).chain([module.len()]);
        let candidates = std::iter::once(bare).filter(|b| *b != module).chain(ends.map(|i| &module[..i]));
        // `multiprocessing.Queue` is a function that makes a `multiprocessing.queues.Queue`.
        let is_it = |m: &str| m == module || !is_made_by_function(module, path) && (m == bare || self.names.origin(db, m, top) == format!("{module}.{top}"));
        candidates.filter(|m| !is_private(m)).find(|m| self.names.module(db, m).is_some_and(|k| k.has(top)) && is_it(m)).map(str::to_string)
    }

    fn imported(&mut self, module: &str, name: &str, is_standard: bool) -> Option<String> {
        if let Some((text, for_types)) = self.found(module, name)
            && !for_types
        {
            return Some(text);
        }
        let wanted = (module.to_string(), name.to_string(), !is_standard);
        if self.wanted.contains(&wanted) {
            return Some(name.to_string());
        }
        // Another thing of this name, here or among those that come.
        if self.bound.contains_key(name) || self.wanted.iter().any(|w| w.1 == name) || ruff_python_stdlib::builtins::is_python_builtin(name, 14, false) {
            return None;
        }
        self.wanted.push(wanted);
        Some(name.to_string())
    }
}

/// `multiprocessing.Queue` is a function, though the stubs say that it is the class.
fn is_made_by_function(module: &str, path: &str) -> bool {
    module == "multiprocessing.queues" && matches!(path, "Queue" | "JoinableQueue" | "SimpleQueue")
}

/// Whether the file writes types to its functions.
pub fn is_typed(s: &Source) -> bool {
    use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
    struct Counts(usize, usize);
    impl<'a> SourceOrderVisitor<'a> for Counts {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if let AnyNodeRef::StmtFunctionDef(f) = node {
                self.0 += usize::from(crate::signature::has_types(f));
                self.1 += 1;
            }
            TraversalSignal::Traverse
        }
    }
    let mut c = Counts(0, 0);
    s.body().iter().for_each(|b| c.visit_stmt(b));
    c.0 * 2 > c.1
}

/// Whether annotations of this function may be read by what decorates it or its class.
pub fn is_read(f: &ast::StmtFunctionDef, class: Option<&ast::StmtClassDef>) -> bool {
    const PLAIN: &[&str] = &["staticmethod", "classmethod", "property", "cached_property", "setter", "getter", "deleter", "abstractmethod", "override", "final", "cache", "lru_cache", "contextmanager", "asynccontextmanager", "wraps", "fixture", "parametrize", "overload", "skipif", "skip", "xfail"];
    let is_plain = |d: &ast::Decorator| {
        let e = match &d.expression {
            ast::Expr::Call(c) => &*c.func,
            e => e,
        };
        matches!(e, ast::Expr::Name(n) if PLAIN.contains(&n.id.as_str())) || matches!(e, ast::Expr::Attribute(a) if PLAIN.contains(&a.attr.as_str()))
    };
    !f.decorator_list.iter().all(is_plain) || f.name.as_str() == "__init__" && class.is_some_and(|c| !c.decorator_list.is_empty())
}
