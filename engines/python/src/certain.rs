//! Which of ty's findings are errors: only what fails in Python on that line, whatever the values.

use std::path::{Path, PathBuf};

use ruff_db::diagnostic::{Diagnostic, DiagnosticId, Severity};
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use crate::text;
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, PythonVersion, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use ty_module_resolver::Module;
use ty_project::{Db, ProjectDatabase, SemanticDb as _};
use ty_python_core::ProgramFile;
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::certainty::{self, Receiver};

/// How to report a finding. None leaves it out.
pub fn level(db: &ProjectDatabase, policy: &Policy, file: File, d: &Diagnostic) -> Option<Severity> {
    use Severity::{Error, Warning};
    // For an older Python than the one here, which the project says it supports.
    if d.is_invalid_syntax() && d.concise_message().to_str().contains("(syntax was ") {
        return Some(Warning);
    }
    let DiagnosticId::Lint(name) = d.id() else {
        return Some(d.severity());
    };
    // Someone who configures one of ty's rules has said what it is.
    if policy.errors.contains(name.as_str()) {
        return Some(d.severity());
    }
    let range = d.range().unwrap_or_default();
    if name.as_str() == "unresolved-reference"
        && let Some(level) = in_notebook(db, file, range)
    {
        return level;
    }
    // Whoever wrote this knows what a type checker says here.
    if is_accepted(db, file, range) {
        return None;
    }
    let certain = !is_expected(db, file, range) && match name.as_str() {
        // `gettext` installs `_` for all modules.
        "unresolved-reference" => &source_text(db, file).as_str()[range] != "_" && !names_come_from_elsewhere(db, file, range) && !is_never_evaluated(db, file, range) && !is_skipped(db, file, range),
        "import-not-found" => !is_optional(db, file, range) && !is_known_elsewhere(db, file, range) && !is_skipped(db, file, range),
        "missing-module-member" => !is_skipped(db, file, range) && !is_optional(db, file, range) && !is_foreign_member(db, file, range),
        "missing-attribute" => is_missing_everywhere(db, file, range),
        "too-many-positional-arguments" | "missing-argument" | "unknown-argument" | "parameter-already-assigned" | "positional-only-parameter-as-kwarg"
        | "abstract-class-instantiation" => {
            is_plain_call(db, file, range, d)
        }
        "no-matching-overload" => fits_no_overload(db, file, range),
        "inconsistent-mro" => !d.concise_message().to_str().contains("Unknown"),
        "duplicate-base" | "cyclic-class-definition" | "invalid-dataclass-field-order"
        | "zero-stepsize-in-slice" | "duplicate-kw-only" | "invalid-named-tuple" | "conflicting-metaclass" => true,
        // About comments for ty and mypy, which only matter to those who run them.
        n if n.contains("ignore-comment") => return None,
        // True for how a parameter is passed, and never wrong when it runs with the calls that are there.
        "lost-keyword-for-regular-parameter" => return None,
        _ => false,
    };
    if certain {
        return Some(Error);
    }
    // These follow from types that ty worked out by itself, and code that nobody checks with types is full of them.
    let is_guessed = name.starts_with("incompatible-") || name.starts_with("redundant-") || name.starts_with("truthiness-")
        || matches!(name.as_str(), "missing-attribute" | "missing-union-attribute" | "possibly-missing-attribute" | "possibly-missing-submodule"
            | "invalid-attribute-access" | "not-subscriptable" | "not-callable" | "not-iterable" | "unsupported-operator" | "unsupported-base"
            | "unsupported-dynamic-base" | "unsupported-bool-conversion" | "invalid-context-manager" | "no-matching-overload");
    // These also compare with what is written down, such as an annotation.
    let is_half_guessed = matches!(name.as_str(), "invalid-argument-type" | "invalid-assignment" | "invalid-await" | "invalid-base" | "invalid-explicit-return" | "invalid-yield"
            | "missing-argument" | "unknown-argument" | "too-many-positional-arguments" | "parameter-already-assigned");
    let is_doubtful = is_guessed && !policy.is_typed || (is_guessed || is_half_guessed) && !is_checked(db, policy, file, range)
        || name.as_str() == "missing-attribute" && is_in_mixin(db, file, range);
    Some(if is_doubtful { Severity::Info } else { d.severity().min(Warning) })
}

/// Whether a comment on the line tells type checkers to say nothing, whichever it is for. ty obeys
/// its own already.
fn is_accepted(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let source = source_text(db, file);
    let source = source.as_str();
    let start = source[..range.start().to_usize()].rfind('\n').map_or(0, |i| i + 1);
    let end = |from: usize| source[from..].find('\n').map_or(source.len(), |i| from + i);
    let first = &source[start..end(range.start().to_usize())];
    let last = &source[range.end().to_usize()..end(range.end().to_usize())];
    let is_told = |line: &str| {
        line.match_indices('#').any(|(at, _)| {
            let comment = line[at + 1..].trim_start();
            ["type: ignore", "type:ignore", "pyright: ignore", "pyright:ignore", "pyrefly: ignore"].iter().any(|t| comment.starts_with(t))
        })
    };
    is_told(first) || is_told(last)
}

/// Whether a type checker would look here. mypy leaves out functions without annotations.
fn is_checked(db: &ProjectDatabase, policy: &Policy, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    policy.checks_everything || ancestors(parsed.syntax().into(), range).iter().all(|n| match n {
        AnyNodeRef::StmtFunctionDef(f) if f.body.first().is_some_and(|s| s.start() <= range.start()) => {
            f.returns.is_some() || f.parameters.iter().any(|p| p.annotation().is_some())
        }
        _ => true,
    })
}

/// Whether it is about `self` in a class that others combine with more classes.
fn is_in_mixin(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let model = SemanticModel::new(db, db.program_file(file));
    let class = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::ExprAttribute(a) => Some(certainty::receiver(&model, &a.value, &a.attr)),
        _ => None,
    });
    matches!(class, Some(Receiver::SelfOf(class)) if has_other_relatives(db, class))
}

/// What the project says about types.
pub struct Policy {
    /// Whether it uses a type checker.
    is_typed: bool,
    /// Whether that is ty, which looks into functions without annotations too.
    checks_everything: bool,
    /// Rules of ty that it calls errors.
    errors: FxHashSet<String>,
}

pub fn policy(db: &ProjectDatabase) -> Policy {
    let root = db.project().root(db).as_std_path();
    let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap_or_default();
    let is_there = |f: &str| root.join(f).is_file();
    let pyproject = read("pyproject.toml");
    let is_typed = ["mypy.ini", ".mypy.ini", "pyrightconfig.json", "basedpyrightconfig.json", "pyrefly.toml", "ty.toml"].iter().any(|f| is_there(f))
        || ["[tool.mypy", "[tool.pyright", "[tool.basedpyright", "[tool.pyrefly", "[tool.ty"].iter().any(|s| pyproject.contains(s))
        || (read("setup.cfg") + &read("tox.ini")).contains("[mypy");
    let table = |text: &str| text.parse::<toml::Table>().ok();
    let ty = table(&read("ty.toml")).filter(|t| !t.is_empty()).map(toml::Value::Table);
    let ty = ty.or_else(|| table(&pyproject)?.get("tool")?.get("ty").cloned());
    let rules = ty.as_ref().and_then(|t| t.get("rules")?.as_table());
    let is_error = |level: &toml::Value| level.as_str().or_else(|| level.get("level")?.as_str()) == Some("error");
    let errors = rules.into_iter().flatten().filter(|(_, level)| is_error(level)).map(|(rule, _)| rule.clone()).collect();
    Policy { is_typed, checks_everything: ty.is_some(), errors }
}

/// Whether names can come from a star import that isn't there, `exec` or `globals()`.
fn names_come_from_elsewhere(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let source = source_text(db, file);
    let unknown_star = parsed.syntax().body.iter().any(|s| {
        matches!(s, Stmt::ImportFrom(i) if i.names.iter().any(|n| n.name.as_str() == "*")
            && SemanticModel::new(db, db.program_file(file)).resolve_module(i.module.as_ref().map(|m| m.as_str()), i.level).is_none())
    });
    // Sphinx gives this one to its configuration.
    let given = &source.as_str()[range] == "tags" && text::disk_path(db, file).is_some_and(|p| p.file_name() == Some("conf.py"));
    unknown_star || given || defines_at_run_time(source.as_str()) || source.as_str().contains("globals()[") || source.as_str().contains("globals().update") || source.as_str().contains("exec(")
}

/// What a name without a definition before it is in a notebook. None if that is no different there.
fn in_notebook(db: &ProjectDatabase, file: File, range: TextRange) -> Option<Option<Severity>> {
    let source = source_text(db, file);
    source.as_notebook()?;
    let name = &source.as_str()[range];
    let is_of_history = |n: &str| n.trim_start_matches("_i").trim_start_matches('_').chars().all(|c| c.is_ascii_digit());
    if matches!(name, "display" | "get_ipython" | "In" | "Out" | "exit" | "quit") || name.starts_with('_') && is_of_history(name) {
        return Some(None);
    }
    // These define names that nobody sees. A cell further down may have run before.
    let has_magic = ["%run", "%pylab", "%store", "%%capture", "%sql", "%%sql", "%R", "%%R", "%load"].iter().any(|m| source.as_str().contains(m));
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    (has_magic || crate::scopes::bound(&parsed.syntax().body).iter().any(|(n, _)| n == name)).then_some(Some(Severity::Warning))
}

/// ty doesn't look at what stands below this condition.
fn defines_at_run_time(source: &str) -> bool {
    source.contains("if not TYPE_CHECKING") || source.contains("if not typing.TYPE_CHECKING")
}

fn ancestors<'a>(root: AnyNodeRef<'a>, range: TextRange) -> Vec<AnyNodeRef<'a>> {
    covering_node(root, range).ancestors().collect()
}

/// Whether a test expects it to fail, or a handler waits for it.
fn is_expected(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let source = source_text(db, file);
    let fails = |e: &Expr| {
        let text = &source.as_str()[e.range()];
        ["raises", "assertRaises", "suppress(", "deprecated_call", "xfail"].iter().any(|t| text.contains(t))
    };
    ancestors(parsed.syntax().into(), range).iter().any(|n| match n {
        AnyNodeRef::StmtWith(w) => w.items.iter().any(|i| fails(&i.context_expr)),
        AnyNodeRef::ExprCall(c) => !c.func.range().contains_range(range) && fails(&c.func),
        AnyNodeRef::StmtFunctionDef(f) => is_decorated_with(parsed.syntax(), source.as_str(), &f.decorator_list, &["xfail", "raises", "expectedfailure", "expected_failure"]),
        AnyNodeRef::StmtTry(t) => {
            let types = ["TypeError", "AttributeError", "NameError", "Exception"];
            let waits = |h: &ruff_python_ast::ExceptHandler| {
                let h = h.as_except_handler().expect("there is one kind");
                h.type_.as_ref().is_none_or(|t| types.iter().any(|w| source.as_str()[t.range()].contains(w)))
            };
            t.body.iter().any(|s| s.range().contains_range(range)) && t.handlers.iter().any(waits)
        }
        _ => false,
    })
}

/// Below a condition that asks for the version of Python, or for the system.
fn is_for_a_version(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let source = source_text(db, file);
    ancestors(parsed.syntax().into(), range).iter().any(|n| {
        let condition = match n {
            AnyNodeRef::StmtIf(s) => source.as_str()[s.range()].lines().next().unwrap_or("").to_string(),
            AnyNodeRef::ExprIf(e) => source.as_str()[e.test.range()].to_string(),
            _ => return false,
        };
        ["version", "py3", "platform", "os.name"].iter().any(|w| condition.to_lowercase().contains(w))
    })
}

/// In a test that runs only with some package or version of Python.
fn is_skipped(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let source = source_text(db, file);
    ancestors(parsed.syntax().into(), range).iter().any(|n| {
        let decorators = match n {
            AnyNodeRef::StmtFunctionDef(f) => &f.decorator_list,
            AnyNodeRef::StmtClassDef(c) => &c.decorator_list,
            _ => return false,
        };
        is_decorated_with(parsed.syntax(), source.as_str(), decorators, &["skip", "requires"])
    })
}

/// Whether a decorator has one of these words, also where the file gives it a shorter name first:
/// `unhashable = pytest.mark.xfail(…)`.
fn is_decorated_with(module: &ast::ModModule, source: &str, decorators: &[ast::Decorator], words: &[&str]) -> bool {
    let has_one = |range: TextRange| {
        let text = source[range].to_lowercase();
        words.iter().any(|w| text.contains(w))
    };
    decorators.iter().any(|d| {
        has_one(d.range())
            || matches!(&d.expression, Expr::Name(n) if module.body.iter().any(|s| {
                matches!(s, Stmt::Assign(a) if matches!(a.targets.as_slice(), [Expr::Name(t)] if t.id == n.id) && has_one(a.value.range()))
            }))
    })
}

/// Annotations that Python keeps as text or evaluates only when asked.
fn is_never_evaluated(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let above = ancestors(parsed.syntax().into(), range);
    let inside = |e: &Option<Box<Expr>>| e.as_ref().is_some_and(|e| e.range().contains_range(range));
    let annotation = above.iter().any(|n| match n {
        AnyNodeRef::Parameter(p) => inside(&p.annotation),
        AnyNodeRef::StmtFunctionDef(f) => inside(&f.returns),
        AnyNodeRef::StmtAnnAssign(a) => a.annotation.range().contains_range(range),
        _ => false,
    });
    // ty looks into quoted types, and Python doesn't.
    let quoted = above.iter().any(|n| matches!(n, AnyNodeRef::ExprStringLiteral(_)));
    let is_local = above.iter().find_map(|n| match n {
        AnyNodeRef::StmtFunctionDef(_) => Some(true),
        AnyNodeRef::StmtClassDef(_) => Some(false),
        _ => None,
    });
    let on_local_name = is_local == Some(true)
        && above.iter().any(|n| matches!(n, AnyNodeRef::StmtAnnAssign(a) if a.simple && a.annotation.range().contains_range(range)));
    quoted || on_local_name || annotation && annotations_wait(db, file)
}

/// Whether annotations are evaluated only when asked, so that they can name what comes later.
pub fn annotations_wait(db: &ProjectDatabase, file: File) -> bool {
    let program = db.program_file(file);
    let later = parsed_module(db, program.python_file(db)).load(db).syntax().body.iter().any(|s| {
        matches!(s, Stmt::ImportFrom(i) if i.module.as_ref().is_some_and(|m| m == "__future__") && i.names.iter().any(|n| &n.name == "annotations"))
    });
    later || program.resolver_environment(db).python_version(db) >= PythonVersion::PY314 || file.is_stub(db)
}

/// Names of packages that differ from what is imported.
pub const PACKAGES: &[(&str, &str)] = &[
    ("PIL", "pillow"), ("yaml", "pyyaml"), ("bs4", "beautifulsoup4"), ("cv2", "opencv"), ("sklearn", "scikit-learn"), ("skimage", "scikit-image"),
    ("dateutil", "python-dateutil"), ("dotenv", "python-dotenv"), ("jwt", "pyjwt"), ("git", "gitpython"), ("attr", "attrs"), ("OpenSSL", "pyopenssl"),
    ("Crypto", "pycryptodome"), ("serial", "pyserial"), ("usb", "pyusb"), ("magic", "python-magic"), ("docx", "python-docx"), ("pptx", "python-pptx"),
    ("fitz", "pymupdf"), ("MySQLdb", "mysqlclient"), ("psycopg2", "psycopg2"), ("google", "google"), ("grpc", "grpcio"), ("markdown", "markdown"),
    ("jose", "python-jose"), ("multipart", "python-multipart"), ("socks", "pysocks"), ("win32api", "pywin32"), ("gi", "pygobject"), ("zmq", "pyzmq"),
    ("Levenshtein", "levenshtein"), ("slugify", "python-slugify"), ("telegram", "python-telegram-bot"), ("discord", "discord"), ("faiss", "faiss"),
    ("haystack", "haystack"), ("ldap", "python-ldap"), ("memcache", "python-memcached"), ("nacl", "pynacl"), ("pkg_resources", "setuptools"),
];

/// Why a module isn't found, to stand behind "Cannot resolve imported module".
pub fn why_missing(db: &ProjectDatabase, file: File, range: TextRange) -> String {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let module = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) if i.level > 0 => Some(String::new()),
        AnyNodeRef::StmtImportFrom(i) => i.module.as_ref().map(|m| m.to_string()),
        AnyNodeRef::Alias(a) => Some(a.name.to_string()),
        _ => None,
    });
    let module = module.unwrap_or_default();
    let top = module.split('.').next().unwrap_or("");
    if top.is_empty() {
        return String::new();
    }
    if let Some(there) = SemanticModel::new(db, program).resolve_module(Some(top), 0)
        && !is_only_a_folder(db, there)
    {
        return if top == module { String::new() } else { format!(": `{top}` is there, and has no such part") };
    }
    let package = package_of(top);
    match wanted_by(db.project().root(db).as_std_path(), &package) {
        Some(list) => format!(": {package} is in {list}, and isn't installed"),
        None if has_module(db, top) => format!(": the project has a `{top}`, in a folder where Python doesn't look for modules"),
        None => ": it isn't installed".to_string(),
    }
}

/// The package that has this module, as far as names tell.
fn package_of(top: &str) -> String {
    let package = PACKAGES.iter().find(|(import, _)| *import == top).map_or(top, |(_, p)| p);
    package.to_lowercase().replace('_', "-")
}

/// Which list of the project names a package.
fn wanted_by(root: &Path, package: &str) -> Option<String> {
    let project = std::fs::read_to_string(root.join("pyproject.toml")).ok().and_then(|t| t.parse::<toml::Table>().ok()).unwrap_or_default();
    let has = |list: &toml::Value| {
        let names = |v: &toml::Value| v.as_str().map(|v| v.split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.')).next().unwrap_or("").to_lowercase().replace(['_', '.'], "-"));
        list.as_array().is_some_and(|l| l.iter().filter_map(names).any(|n| n == package)) || list.as_table().is_some_and(|t| t.keys().any(|k| k.to_lowercase().replace(['_', '.'], "-") == package))
    };
    let lists = |kind: &str, groups: Option<&toml::Value>| groups?.as_table()?.iter().find(|(_, list)| has(list)).map(|(name, _)| format!("the {kind} `{name}` of pyproject.toml"));
    let of_project = project.get("project");
    let poetry = project.get("tool").and_then(|t| t.get("poetry"));
    if of_project.and_then(|p| p.get("dependencies")).or(poetry.and_then(|p| p.get("dependencies"))).is_some_and(has) {
        return Some("`dependencies` of pyproject.toml".into());
    }
    lists("extra", of_project.and_then(|p| p.get("optional-dependencies"))).or_else(|| lists("group", project.get("dependency-groups"))).or_else(|| {
        let groups = poetry?.get("group")?.as_table()?;
        groups.iter().find(|(_, g)| g.get("dependencies").is_some_and(has)).map(|(name, _)| format!("the group `{name}` of pyproject.toml"))
    }).or_else(|| {
        let folders = ["", "requirements", "tests", "docs"];
        let file = folders.iter().flat_map(|f| package_lists(&root.join(f))).find(|f| lists_package(std::slice::from_ref(f), package))?;
        Some(file.strip_prefix(root).unwrap_or(&file).display().to_string())
    })
}

/// Whether the package is one that the project says it needs and only isn't installed, or the module
/// is in a folder of the project that some code puts on the search path.
fn is_known_elsewhere(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let source = source_text(db, file);
    let above = ancestors(parsed.syntax().into(), range);
    let name = above.iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) if i.level > 0 => Some(String::new()),
        AnyNodeRef::StmtImportFrom(i) => i.module.as_ref().map(|m| m.to_string()),
        AnyNodeRef::Alias(a) => Some(a.name.to_string()),
        _ => None,
    });
    // Folders and files whose names Python can't write in an import, such as `migrations/0002_more.py`.
    // `importlib` loads them, and what is next to them is there.
    let next_to = above.iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) if i.level > 0 => text::disk_path(db, file)?.ancestors().nth(i.level as usize).map(|p| (p, i.module.as_ref())),
        _ => None,
    });
    if let Some((folder, module)) = next_to {
        let path = module.map_or(folder.to_path_buf(), |m| folder.join(m.replace('.', "/")));
        let is_compiled = path.parent().zip(path.file_name()).is_some_and(|(folder, name)| is_compiled(folder.as_std_path(), name));
        return path.as_std_path().is_dir() || path.with_extension("py").as_std_path().is_file() || path.with_extension("pyi").as_std_path().is_file() || is_compiled;
    }
    let name = name.unwrap_or_else(|| source.as_str()[range].to_string());
    let top = name.split('.').next().unwrap_or("");
    if top.is_empty() {
        return false;
    }
    // A test that writes the module first.
    let text = source.as_str();
    if text.contains("sys.path") || text.contains("syspath") || text.contains(&format!("{top}.py")) || text.contains(&format!("\"{top}\"")) {
        return true;
    }
    // The package is there, and this part of it isn't, unless it is compiled.
    if let Some(there) = SemanticModel::new(db, program).resolve_module(Some(top), 0)
        && !is_only_a_folder(db, there)
    {
        return is_compiled_part(db, program, &name);
    }
    let package = package_of(top);
    // An example or a member of a workspace has its own list.
    let root = db.project().root(db);
    let path = text::disk_path(db, file);
    let folders = path.iter().flat_map(|p| p.ancestors().skip(1)).take_while(|p| *p != root && p.starts_with(root));
    let near = folders.filter(|d| lists_package(&package_lists(d.as_std_path()), &package)).count() > 0;
    near || is_mentioned_in_project(db, &package) || has_module(db, top)
}

/// Whether some part of `a.b.c` is a module that is not written in Python.
fn is_compiled_part(db: &ProjectDatabase, program: ProgramFile<'_>, name: &str) -> bool {
    let model = SemanticModel::new(db, program);
    name.match_indices('.').any(|(at, _)| {
        let part = name[at + 1..].split('.').next().unwrap_or("");
        model.resolve_module(Some(&name[..at]), 0).is_some_and(|package| is_compiled_in(db, package, part))
    })
}

/// Whether a package has this module, in another language than Python.
fn is_compiled_in(db: &ProjectDatabase, package: Module<'_>, name: &str) -> bool {
    let folder = package.file(db).and_then(|f| text::disk_path(db, f)?.parent().map(|p| p.as_std_path().to_path_buf()));
    folder.is_some_and(|folder| is_compiled(&folder, name))
}

/// Whether a folder has the module `name` as a program library, or as what one is built from.
fn is_compiled(folder: &Path, name: &str) -> bool {
    let is_it = |file: &str| {
        file.strip_prefix(name).and_then(|rest| rest.strip_prefix('.')).is_some_and(|rest| {
            rest.split('.').any(|e| matches!(e, "so" | "pyd" | "dll" | "dylib" | "pyx" | "pxd" | "c" | "cpp" | "cc" | "cxx" | "rs"))
        })
    };
    !name.is_empty() && std::fs::read_dir(folder).into_iter().flatten().flatten().any(|f| f.file_name().to_str().is_some_and(is_it))
}

fn has_module(db: &ProjectDatabase, top: &str) -> bool {
    db.project().files(db).iter().any(|f| {
        let Some(path) = text::disk_path(db, f) else { return false };
        path.file_stem() == Some(top) || path.file_name() == Some("__init__.py") && path.parent().and_then(|p| p.file_name()) == Some(top)
    })
}

/// Whether a file that lists packages has this one.
fn is_mentioned_in_project(db: &ProjectDatabase, package: &str) -> bool {
    let root = db.project().root(db).as_std_path();
    let mut files = package_lists(root);
    for folder in ["requirements", "tests", "docs"] {
        files.extend(package_lists(&root.join(folder)));
    }
    lists_package(&files, package)
}

/// The files of a folder that say which packages are needed.
fn package_lists(folder: &Path) -> Vec<PathBuf> {
    let names = ["pyproject.toml", "setup.py", "setup.cfg", "tox.ini", "noxfile.py", "Pipfile", "environment.yml", "uv.lock", "poetry.lock", "pdm.lock", "pylock.toml", "Pipfile.lock"];
    let is_list = |p: &PathBuf| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        names.contains(&&*name) || p.to_string_lossy().contains("requirements") && p.is_file()
    };
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|f| f.path()).filter(is_list).collect()
}

fn lists_package(files: &[PathBuf], wanted: &str) -> bool {
    let is_word = |text: &str| {
        let text = text.to_lowercase().replace('_', "-");
        text.match_indices(wanted).any(|(at, w)| {
            let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
            edge(text[..at].chars().next_back()) && edge(text[at + w.len()..].chars().next())
        })
    };
    files.iter().any(|f| std::fs::read_to_string(f).is_ok_and(|t| is_word(&t)))
}

/// In a `try` that handles a missing module, below a condition, or for type checkers only.
fn is_optional(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    ancestors(parsed.syntax().into(), range).iter().any(|n| match n {
        AnyNodeRef::StmtTry(t) => t.body.iter().any(|s| s.range().contains_range(range)) && !t.handlers.is_empty(),
        AnyNodeRef::StmtIf(_) => true,
        AnyNodeRef::ExceptHandlerExceptHandler(_) => true,
        AnyNodeRef::StmtWith(w) => w.items.iter().any(|i| source_text(db, file).as_str()[i.range()].contains("suppress")),
        _ => false,
    })
}

/// Whether the module with a missing member is not the project's own, or makes its names when it runs.
fn is_foreign_member(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let model = SemanticModel::new(db, program);
    let module = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) => model.resolve_module(i.module.as_ref().map(|m| m.as_str()), i.level),
        _ => None,
    });
    // One that takes a name from itself has it already.
    let Some(module) = module.filter(|m| m.file(db) != Some(file)) else { return true };
    // The standard library is known exactly, but for what starts with `_`.
    let source = source_text(db, file);
    let member = source.as_str()[range].split_whitespace().next().unwrap_or("");
    !is_known_module(db, module, member) || is_compiled_in(db, module, member) || is_beside_a_package(db, module)
}

/// Whether nothing but a folder has this name, which says little: `examples/celery` makes no
/// package `celery`, and `google` belongs to many packages.
fn is_only_a_folder(db: &ProjectDatabase, module: Module<'_>) -> bool {
    module.file(db).is_none() || is_beside_a_package(db, module)
}

/// Whether a folder of the project hides a package that the project needs, for one who starts from
/// next to it: `examples/pydantic`.
fn is_beside_a_package(db: &ProjectDatabase, module: Module<'_>) -> bool {
    let root = db.project().root(db);
    let name = module.name(db).as_str();
    let top = name.split('.').next().unwrap_or(name);
    let Some(path) = module.file(db).and_then(|f| text::disk_path(db, f)) else { return false };
    let Some(folder) = path.ancestors().find(|p| p.file_stem() == Some(top)).and_then(|p| p.parent()) else { return false };
    folder != root && *folder != *root.join("src") && is_mentioned_in_project(db, &top.to_lowercase().replace('_', "-"))
}

/// Whether everything in a module can be seen, so that what it lacks is not there.
fn is_known_module(db: &ProjectDatabase, module: Module<'_>, member: &str) -> bool {
    let (Some(path), Some(source)) = (module.search_path(db), module.file(db)) else { return false };
    if path.is_standard_library() {
        return !member.starts_with('_') && !certainty::real_source_has(db, db.program_file(source), member);
    }
    let text = source_text(db, source);
    let is_quoted = [format!("'{member}'"), format!("\"{member}\"")].iter().any(|q| text.as_str().contains(q));
    path.is_first_party() && !source.is_stub(db) && !makes_names(text.as_str()) && !is_quoted
}

fn makes_names(source: &str) -> bool {
    ["def __getattr__", "globals()", "vars()", "sys.modules", "exec("].iter().any(|t| source.contains(t))
}

/// Whether no class or object anywhere in the project has an attribute of this name. Mixins, and
/// narrower types than an annotation says, make ty miss attributes that are there.
fn is_missing_everywhere(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let Some(attribute) = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::ExprAttribute(a) => Some(*a),
        _ => None,
    }) else {
        return false;
    };
    // `other._Class__name` is what another class calls `__name`.
    let name = attribute.attr.as_str();
    let name = name.strip_prefix('_').and_then(|n| n.find("__").filter(|at| *at > 0).map(|at| &n[at..])).filter(|n| n.len() > 2).unwrap_or(name);
    if is_never_evaluated(db, file, range) {
        return false;
    }
    // Asked for first, or handled when it isn't there.
    let guarded = ancestors(parsed.syntax().into(), range).iter().any(|n| match n {
        AnyNodeRef::StmtTry(t) => !t.handlers.is_empty(),
        AnyNodeRef::StmtFunctionDef(f) => source_text(db, file).as_str()[f.range()].contains("hasattr("),
        _ => false,
    });
    if guarded {
        return false;
    }
    let model = SemanticModel::new(db, db.program_file(file));
    if let Some(module) = certainty::module(&model, &attribute.value) {
        // Anyone can put a name into a module.
        if !attribute.ctx.is_load() {
            return false;
        }
        let own = module.search_path(db).is_some_and(|p| p.is_first_party());
        // A submodule that something else has to import, or a name that other code puts there.
        let elsewhere = own && (is_named(db, name, true) || model.resolve_module(Some(&format!("{}.{name}", module.name(db))), 0).is_some());
        return !elsewhere && !is_skipped(db, file, range) && !is_for_a_version(db, file, range) && is_known_module(db, module, name);
    }
    if is_named(db, name, true) {
        return false;
    }
    // Libraries can make attributes in ways no stub knows. What the project's own classes and the
    // standard library have is known.
    if says_other_than_it_gives(&model, parsed.syntax(), &attribute.value) {
        return false;
    }
    match certainty::receiver(&model, &attribute.value, &attribute.attr) {
        Receiver::Known => !may_be_of_a_subclass(db, &model, attribute),
        // A mixin uses what the classes it is mixed into have.
        Receiver::SelfOf(class) => !source_text(db, file).as_str().contains("setattr(") && !has_other_relatives(db, class),
        Receiver::Unknown => false,
    }
}

/// Whether a value comes from a function of the project whose annotation promises a type and whose
/// code gives something that nobody can tell the type of: `def print(…) -> str: return handler(…)`.
fn says_other_than_it_gives(model: &SemanticModel, module: &ast::ModModule, value: &Expr) -> bool {
    match value {
        Expr::Call(c) => certainty::gives_anything(model, &c.func),
        // Each value that the function, or else the file, gives the variable.
        Expr::Name(n) => {
            let above = ancestors(module.into(), value.range());
            let body = above.iter().find_map(|a| if let AnyNodeRef::StmtFunctionDef(f) = a { Some(&f.body) } else { None }).unwrap_or(&module.body);
            let mut found = Assigned { name: &n.id, calls: Vec::new() };
            walk_body(&mut found, body);
            found.calls.iter().any(|c| certainty::gives_anything(model, &c.func))
        }
        _ => false,
    }
}

/// The calls whose results a variable gets.
struct Assigned<'a> {
    name: &'a Name,
    calls: Vec<&'a ast::ExprCall>,
}

impl<'a> SourceOrderVisitor<'a> for Assigned<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        let is_it = |t: &Expr| matches!(t, Expr::Name(n) if n.id == *self.name);
        let from = match node {
            AnyNodeRef::StmtAssign(a) if a.targets.iter().any(is_it) => &*a.value,
            AnyNodeRef::StmtFor(f) if is_it(&f.target) => &*f.iter,
            AnyNodeRef::Comprehension(c) if is_it(&c.target) => &c.iter,
            _ => return TraversalSignal::Traverse,
        };
        if let Expr::Call(call) = from {
            self.calls.push(call);
        }
        TraversalSignal::Traverse
    }
}

/// Whether a subclass has this attribute in another way. An object that is said to be a `date` can
/// be a `datetime`: that is all that is left of "a `date` or a `datetime`".
fn may_be_of_a_subclass(db: &ProjectDatabase, model: &SemanticModel, attribute: &ast::ExprAttribute) -> bool {
    let name = attribute.attr.as_str();
    // What a class makes when it is called is of this class.
    if let Expr::Call(c) = &*attribute.value
        && certainty::callee(model, &c.func).is_some_and(|c| c.is_class)
    {
        return false;
    }
    certainty::classes(model, &attribute.value).into_iter().flatten().filter_map(|all| all.first().copied()).any(|(file, class)| {
        let source = source_text(db, file);
        // These say what an object can do, not what it is.
        if file.is_stub(db) && file.path(db).as_str().rsplit('/').next().is_some_and(|f| ["typing.pyi", "typing_extensions.pyi", "io.pyi", "_io.pyi", "abc.pyi", "_collections_abc.pyi", "numbers.pyi"].contains(&f)) {
            return !matches!(class.as_str(), "StringIO" | "BytesIO");
        }
        let is_base = |l: &str| l.starts_with("class ") && l.split_once('(').is_some_and(|(_, bases)| text::has_word(bases, class));
        file.is_stub(db) && text::has_word(source.as_str(), name) && source.as_str().lines().any(is_base)
            || !file.is_stub(db) && is_defined_again(db, name) && !subclasses(db, Word::new(db, class.to_string(), false)).is_empty()
    })
}

/// Whether a call goes to one function or class that is written as it is called.
fn is_plain_call(db: &ProjectDatabase, file: File, range: TextRange, d: &Diagnostic) -> bool {
    let words = d.headline_message().to_string() + &d.concise_message().to_str();
    // `super().__init__(*args)` in a mixin, and classes that a library builds.
    // One of several functions, or what `partial` keeps for later.
    let is_open = words.contains("Union variant") || words.contains("class `partial`");
    if is_open || words.contains("object.__init__") || words.contains("object.__new__") {
        return false;
    }
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let model = SemanticModel::new(db, program);
    // It is about the whole call or about one argument, which can be a call too.
    // One without a parameter has no argument to point at.
    let is_told = |c: &ast::ExprCall| {
        let name = match &*c.func {
            Expr::Name(n) => &n.id,
            Expr::Attribute(a) => &a.attr.id,
            _ => return false,
        };
        words.contains("expected 0") && (words.contains(&format!("`{name}`")) || words.contains(&format!(".{name}`")))
    };
    let is_of_all = matches!(d.id().as_str(), "missing-argument" | "abstract-class-instantiation");
    let Some(call) = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::ExprCall(c) if is_of_all || c.arguments.range().contains_range(range) || c.range() == range && is_told(c) => Some(*c),
        _ => None,
    }) else {
        return false;
    };
    let splat = call.arguments.args.iter().any(Expr::is_starred_expr) || call.arguments.keywords.iter().any(|k| k.arg.is_none());
    if splat {
        return false;
    }
    let Some(callee) = certainty::callee(&model, &call.func) else { return false };
    // A subclass may have the method with other parameters.
    if let Expr::Attribute(a) = &*call.func
        && let Receiver::SelfOf(class) = certainty::receiver(&model, &a.value, &a.attr)
        && is_named(db, class, false)
        && (is_defined_again(db, a.attr.as_str()) || has_other_relatives(db, class))
    {
        return false;
    }
    if let Expr::Attribute(a) = &*call.func
        && may_be_of_a_subclass(db, &model, a)
    {
        return false;
    }
    let source = source_text(db, callee.file);
    let source = source.as_str();
    // Stubs call methods abstract that Python doesn't stop at, such as those of `tzinfo`.
    if d.id().as_str() == "abstract-class-instantiation" {
        let is_checked = !callee.file.is_stub(db) || certainty::real_source_has(db, db.program_file(callee.file), "abstractmethod");
        if !source.contains("abstractmethod") || !is_checked || !certainty::stops_at_abstract_methods(&model, &call.func) {
            return false;
        }
    }
    // `method = staticmethod(method)` below it.
    let again = format!("{} = ", callee.name);
    let is_replaced = source.lines().any(|l| l.trim_start().starts_with(&again))
        || defines_at_run_time(source) && source.matches(&format!("def {}(", callee.name)).count() > 1;
    // Fields without a type, which ty doesn't know as fields.
    let has_other_fields = callee.is_class && (source.contains("attr.ib(") || source.contains("attrib("));
    !is_replaced && !has_other_fields
}

fn fits_no_overload(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let call = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::ExprCall(c) => Some(*c),
        _ => None,
    });
    // Python takes one argument here, which the stub doesn't say.
    call.filter(|c| !matches!(&*c.func, Expr::Attribute(a) if &a.attr == "adapt")).is_some_and(|c| certainty::fits_no_overload(&SemanticModel::new(db, program), c))
}

/// Whether a class that has this one as a base, near or far, has another base too. What `self`
/// has can come from there.
fn has_other_relatives(db: &ProjectDatabase, class: &str) -> bool {
    // Its name says what it is for, though nothing here uses it.
    if class.ends_with("Mixin") || class.ends_with("MixIn") {
        return true;
    }
    let (mut seen, mut next) = (FxHashSet::default(), vec![Name::new(class)]);
    while let Some(name) = next.pop() {
        for (sub, others) in subclasses(db, Word::new(db, name.to_string(), false)) {
            if others.iter().any(|o| !["object", "Generic", "Protocol", "ABC"].contains(&o.as_str())) {
                return true;
            }
            if seen.insert(sub.clone()) {
                next.push(sub.clone());
            }
        }
    }
    false
}

/// Classes of the project with a base of this name, and their other bases.
#[salsa::tracked(returns(ref))]
fn subclasses<'db>(db: &'db dyn Db, word: Word<'db>) -> Vec<(Name, Vec<Name>)> {
    let base = Name::new(word.text(db));
    let mut out = Vec::new();
    for f in &db.project().files(db) {
        for (class, bases) in &names(db, db.program_file(f)).classes_with_bases {
            if bases.contains(&base) {
                out.push((class.clone(), bases.iter().filter(|b| **b != base).cloned().collect()));
            }
        }
    }
    out
}

/// Classes of the project that name this one as a base, whatever it is called there.
pub fn named_as_base(db: &ProjectDatabase, base: &str) -> Vec<(File, String)> {
    let mut out = Vec::new();
    for f in &db.project().files(db) {
        let names = names(db, db.program_file(f));
        let is_it = |b: &Name| b == base || names.aliases.iter().any(|(alias, of)| alias == b && of == base);
        out.extend(names.classes_with_bases.iter().filter(|(_, bases)| bases.iter().any(is_it)).map(|(class, _)| (f, class.to_string())));
    }
    out
}

/// Whether the project has more than one function of this name.
#[salsa::tracked]
fn is_defined_more_than_once<'db>(db: &'db dyn Db, word: Word<'db>) -> bool {
    let name = Name::new(word.text(db));
    let all = db.project().files(db);
    all.iter().map(|f| names(db, db.program_file(f)).functions.iter().filter(|n| **n == name).count()).sum::<usize>() > 1
}

fn is_defined_again(db: &ProjectDatabase, name: &str) -> bool {
    *is_defined_more_than_once(db, Word::new(db, name.to_string(), false))
}

pub fn prepare(db: &ProjectDatabase, file: File) {
    names(db, db.program_file(file));
}

/// Names of a file that say whether something is missing.
#[derive(Default, PartialEq, Eq)]
struct Names {
    /// What classes and objects get as attributes, in any way a reader can see.
    attributes: FxHashSet<Name>,
    /// Classes that others have as a base.
    bases: FxHashSet<Name>,
    classes_with_bases: Vec<(Name, Vec<Name>)>,
    /// `import a as b` and `b = a`: first `b`, then `a`.
    aliases: Vec<(Name, Name)>,
    /// Methods, one entry for each time they are defined.
    functions: Vec<Name>,
    classes: usize,
}

impl<'a> SourceOrderVisitor<'a> for Names {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::StmtClassDef(c) => {
                self.classes += 1;
                let mut bases = Vec::new();
                for base in c.bases() {
                    let base = if let Expr::Subscript(s) = base { &s.value } else { base };
                    bases.push(match base {
                        Expr::Name(n) => n.id.clone(),
                        Expr::Attribute(a) => a.attr.id.clone(),
                        // Made by a call, so anything.
                        _ => Name::new_static("?"),
                    });
                }
                self.bases.extend(bases.iter().cloned());
                self.classes_with_bases.push((c.name.id.clone(), bases));
                for s in &c.body {
                    match s {
                        Stmt::FunctionDef(f) => {
                            self.attributes.insert(f.name.id.clone());
                            self.functions.push(f.name.id.clone());
                        }
                        Stmt::ClassDef(c) => _ = self.attributes.insert(c.name.id.clone()),
                        _ => {}
                    }
                }
            }
            // Below a condition in a class.
            AnyNodeRef::StmtFunctionDef(f) if self.classes > 0 => _ = self.attributes.insert(f.name.id.clone()),
            AnyNodeRef::Alias(a) => self.aliases.extend(a.asname.as_ref().map(|n| (n.id.clone(), a.name.id.clone()))),
            AnyNodeRef::StmtAssign(a) => {
                if let ([Expr::Name(n)], Expr::Name(ast::ExprName { id: of, .. }) | Expr::Attribute(ast::ExprAttribute { attr: ast::Identifier { id: of, .. }, .. })) = (a.targets.as_slice(), &*a.value)
                    && of.starts_with(char::is_uppercase)
                {
                    self.aliases.push((n.id.clone(), of.clone()));
                }
            }
            AnyNodeRef::ExprAttribute(a) if !a.ctx.is_load() => _ = self.attributes.insert(a.attr.id.clone()),
            AnyNodeRef::ExprName(n) if self.classes > 0 && !n.ctx.is_load() => _ = self.attributes.insert(n.id.clone()),
            AnyNodeRef::Keyword(k) => self.attributes.extend(k.arg.as_ref().map(|a| a.id.clone())),
            // `setattr`, `__slots__`, `namedtuple`, `type(…)`.
            AnyNodeRef::ExprStringLiteral(s) => {
                let s = s.value.to_str();
                if s.len() < 200 {
                    self.attributes.extend(s.split(|c: char| c != '_' && !c.is_alphanumeric()).filter(|w| is_identifier(w)).map(Name::new));
                }
            }
            _ => {}
        }
        TraversalSignal::Traverse
    }

    fn leave_node(&mut self, node: AnyNodeRef<'a>) {
        if matches!(node, AnyNodeRef::StmtClassDef(_)) {
            self.classes -= 1;
        }
    }
}

#[salsa::tracked(returns(ref))]
fn names(db: &dyn Db, file: ProgramFile<'_>) -> Names {
    let parsed = parsed_module(db, file.python_file(db));
    let module = parsed.load_then_clear_on_drop(db);
    let mut names = Names::default();
    walk_body(&mut names, &module.syntax().body);
    names
}

fn is_identifier(w: &str) -> bool {
    !w.is_empty() && !w.starts_with(|c: char| c.is_ascii_digit()) && w.chars().all(|c| c == '_' || c.is_alphanumeric())
}

#[salsa::interned]
struct Word<'db> {
    #[returns(ref)]
    text: String,
    is_attribute: bool,
}

#[salsa::tracked]
fn is_named_in_project<'db>(db: &'db dyn Db, word: Word<'db>) -> bool {
    let name = Name::new(word.text(db));
    db.project().files(db).iter().any(|f| {
        let names = names(db, db.program_file(f));
        if *word.is_attribute(db) { names.attributes.contains(&name) } else { names.bases.contains(&name) }
    })
}

/// Whether an attribute of this name, or else a base class, is anywhere in the project.
fn is_named(db: &ProjectDatabase, name: &str, is_attribute: bool) -> bool {
    *is_named_in_project(db, Word::new(db, name.to_string(), is_attribute))
}
