//! Which of ty's findings are errors: only what fails in Python on that line, whatever the values.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_db::diagnostic::{Diagnostic, DiagnosticId, Severity};
use ruff_db::file_revision::FileRevision;
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_python_ast::find_node::covering_node;
use ruff_python_ast::name::Name;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use crate::{env, meant, moving, packages, sure, text};
use ruff_python_ast::{self as ast, AnyNodeRef, Expr, PythonVersion, Stmt};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::{FxHashMap, FxHashSet};
use ty_module_resolver::Module;
use ty_project::{Db, ProjectDatabase, SemanticDb as _};
use ty_python_core::ProgramFile;
use ty_python_semantic::HasType;
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::Type;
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
    // Functions with `@cache` and `@cached_property` are kept as what they are without.
    if name.as_str() == "missing-attribute" && [".cache_clear", ".cache_info", ".cache_parameters", ".__wrapped__"].iter().any(|a| source_text(db, file).as_str()[range].ends_with(a)) {
        return None;
    }
    // Whoever wrote this knows what a type checker says here.
    if is_accepted(db, file, range, name.as_str()) {
        return None;
    }
    let certain = !is_expected(db, file, range) && !is_skipped(db, file, range) && match name.as_str() {
        // `gettext` installs `_` for all modules.
        "unresolved-reference" => !is_given(db, &source_text(db, file).as_str()[range]) && !names_come_from_elsewhere(db, file, range) && !is_never_evaluated(db, file, range),
        "import-not-found" => !is_written_later(db, file, range) && !is_optional(db, file, range) && !is_known_elsewhere(db, file, range) && (!has_nothing_installed(db, file) || is_of_project(db, file, range) || meant::by(db, file, d).is_some()),
        "missing-module-member" => !is_written_later(db, file, range) && !is_for_another_system(db, file, d) && !is_optional(db, file, range) && !is_foreign_member(db, file, range),
        "missing-attribute" => !is_for_another_system(db, file, d) && is_missing_everywhere(db, file, range),
        "too-many-positional-arguments" | "missing-argument" | "unknown-argument" | "parameter-already-assigned" | "positional-only-parameter-as-kwarg"
        | "abstract-class-instantiation" => {
            !is_never_evaluated(db, file, range) && is_plain_call(db, file, range, d)
        }
        "no-matching-overload" => !is_never_evaluated(db, file, range) && fits_no_overload(db, file, range),
        "inconsistent-mro" => has_class(db, file, range, |model, _, class| certainty::bases_are_known(model, class)),
        // Pydantic finds the default of a field in its annotation too.
        "invalid-dataclass-field-order" => has_class(db, file, range, |_, source, class| {
            class.decorator_list.iter().any(|d| {
                let name = source[d.expression.range()].split('(').next().unwrap_or("");
                name == "dataclasses.dataclass" || !name.contains('.') && source.lines().any(|l| l.starts_with("from dataclasses import") && text::has_word(l, name))
            })
        }),
        "duplicate-base" | "cyclic-class-definition"
        | "zero-stepsize-in-slice" | "duplicate-kw-only" | "invalid-named-tuple" => true,
        "conflicting-metaclass" => {
            let message = d.concise_message().to_str().into_owned();
            let named: Vec<&str> = message.split('`').skip(1).step_by(2).map(|n| n.rsplit('.').next().unwrap_or(n)).collect();
            // The same one, out of two environments of a repository. There is only one when it runs.
            if matches!(named.as_slice(), [_, a, _, b, ..] if a == b) {
                return None;
            }
            true
        }
        // About comments for ty and mypy, which only matter to those who run them.
        n if n.contains("ignore-comment") => return None,
        // True for how a parameter is passed, and never wrong when it runs with the calls that are there.
        "lost-keyword-for-regular-parameter" => return None,
        _ => false,
    };
    let certain = certain || is_to_work(db, file, range) && !is_never_evaluated(db, file, range) && sure::fails(db, file, range, d);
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
    // Of the functions that a name can stand for, one doesn't fit, and others do.
    let is_of_many = d.sub_diagnostics().iter().any(|s| s.concise_message().to_str().contains("Union variant"));
    // `if fetch():` without the `await` is always true.
    if name.starts_with("redundant-condition") && sure::forgotten_await(db, file, d).is_some() {
        return Some(Warning);
    }
    let is_doubtful = is_of_many || is_guessed && !policy.is_typed || (is_guessed || is_half_guessed) && !is_checked(db, policy, file, range)
        || name.as_str() == "missing-attribute" && is_in_mixin(db, file, range);
    Some(if is_doubtful { Severity::Info } else { d.severity().min(Warning) })
}

/// Whether a comment on the line tells type checkers to say nothing, whichever it is for. ty obeys
/// its own already. For linters, it has to name what they call it.
fn is_accepted(db: &ProjectDatabase, file: File, range: TextRange, rule: &str) -> bool {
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
    let names: &[&str] = match rule {
        "unresolved-reference" => &["F821", "E0602", "undefined-variable"],
        "missing-attribute" => &["E1101", "no-member"],
        "import-not-found" => &["E0401", "import-error"],
        "missing-module-member" => &["E0611", "no-name-in-module"],
        "missing-argument" => &["E1120", "no-value-for-parameter"],
        "unknown-argument" => &["E1123", "unexpected-keyword-arg"],
        "too-many-positional-arguments" => &["E1121", "too-many-function-args"],
        _ => &[],
    };
    let is_silenced = |line: &str| {
        let comment = line.find('#').map_or("", |at| &line[at..]);
        (comment.contains("noqa:") || comment.contains("pylint: disable") || comment.contains("pylint:disable")) && names.iter().any(|n| comment.contains(n))
    };
    is_told(first) || is_told(last) || !names.is_empty() && {
        is_silenced(first) || is_silenced(last)
            // On a line of its own, for what comes below it.
            || source.contains("pylint") && source[..start].lines().any(|l| l.trim_start().starts_with("# pylint") && is_silenced(l))
    }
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

pub fn policy(db: &ProjectDatabase, file: File) -> Policy {
    let root = packages::home(db, file).as_std_path();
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

pub fn ancestors<'a>(root: AnyNodeRef<'a>, range: TextRange) -> Vec<AnyNodeRef<'a>> {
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
            let types = ["TypeError", "AttributeError", "NameError", "Exception", "IndexError", "LookupError", "ValueError", "re.error", "PatternError"];
            let waits = |h: &ruff_python_ast::ExceptHandler| {
                let h = h.as_except_handler().expect("there is one kind");
                h.type_.as_ref().is_none_or(|t| types.iter().any(|w| source.as_str()[t.range()].contains(w)))
            };
            t.body.iter().any(|s| s.range().contains_range(range)) && t.handlers.iter().any(waits)
        }
        _ => false,
    })
}

/// Whether the code there isn't in a test that is skipped or waits for an exception.
pub fn is_to_work(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    !is_expected(db, file, range) && !is_skipped(db, file, range) && !is_for_a_version(db, file, range)
}

/// Asks something of the class around a place.
fn has_class(db: &ProjectDatabase, file: File, range: TextRange, ask: impl Fn(&SemanticModel, &str, &ast::StmtClassDef) -> bool) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let above = ancestors(parsed.syntax().into(), range);
    let class = above.iter().rev().find_map(|n| if let AnyNodeRef::StmtClassDef(c) = n { Some(*c) } else { None });
    class.is_some_and(|c| ask(&SemanticModel::new(db, program), source_text(db, file).as_str(), c))
}

/// Names that a program puts into modules: `gettext` its `_`, Salt `__opts__`, and
/// `function.__globals__["device"] = …` any.
fn is_given(db: &ProjectDatabase, name: &str) -> bool {
    name == "_" || name.len() > 4 && name.starts_with("__") && name.ends_with("__") || together(db).globals.contains(name)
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
        ["version", "py3", "platform", "os.name", "windows", "darwin", "macos"].iter().any(|w| condition.to_lowercase().contains(w))
    })
}

/// Whether another system has it, and the file is about other systems.
fn is_for_another_system(db: &ProjectDatabase, file: File, d: &Diagnostic) -> bool {
    let says = |t: &str| t.contains("on other Python versions or platforms");
    if !says(&d.concise_message().to_str()) && !d.sub_diagnostics().iter().any(|s| says(&s.concise_message().to_str())) {
        return false;
    }
    let text = source_text(db, file).as_str().to_lowercase();
    runs_newer(db, file) || ["windows", "win32", "winreg", "msvcrt", "darwin", "macos", "linux", "iocp"].iter().any(|w| text.contains(w))
}

/// Whether the code is read as the oldest Python that the project supports, while a newer one runs it.
fn runs_newer(db: &ProjectDatabase, file: File) -> bool {
    let environment = db.program_file(file).resolver_environment(db);
    let read_as = environment.python_version(db).minor;
    let runs = |p: &ty_module_resolver::SearchPath| {
        let folder = p.as_system_path()?.components().find_map(|c| c.as_str().strip_prefix("python3."))?;
        folder.parse::<u8>().ok()
    };
    ty_module_resolver::search_paths(db, environment, ty_module_resolver::ModuleResolveMode::Typing).filter_map(runs).any(|v| v > read_as)
}

/// In a test that runs only with some package or version of Python.
fn is_skipped(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let source = source_text(db, file);
    let of_file = |s: &Stmt| matches!(s, Stmt::Assign(a) if matches!(a.targets.as_slice(), [Expr::Name(n)] if n.id == "pytestmark") && source.as_str()[a.value.range()].contains("skip"));
    // `pytest.importorskip("package")` skips the file where there is no such package.
    let without_package = |s: &Stmt| {
        let value = match s {
            Stmt::Assign(a) => &a.value,
            Stmt::Expr(e) => &e.value,
            _ => return false,
        };
        matches!(&**value, Expr::Call(c) if source.as_str()[c.func.range()].ends_with("importorskip")
            && matches!(c.arguments.args.first(), Some(Expr::StringLiteral(s)) if SemanticModel::new(db, db.program_file(file)).resolve_module(Some(s.value.to_str()), 0).is_none()))
    };
    parsed.syntax().body.iter().any(|s| of_file(s) || without_package(s)) || ancestors(parsed.syntax().into(), range).iter().any(|n| {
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
    // ty looks into quoted types, and Python doesn't. A text as a whole is a value.
    let quoted = above.iter().any(|n| matches!(n, AnyNodeRef::ExprStringLiteral(s) if s.range() != range));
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

/// Whether the build or a tool writes the module that isn't there, such as `_version.py`: git ignores it, or the settings name it.
fn is_written_later(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let above = ancestors(parsed.syntax().into(), range);
    let model = SemanticModel::new(db, program);
    let inside = |package: &str| {
        let module = model.resolve_module(Some(package), 0)?;
        let path = module.file(db)?.path(db).as_system_path()?;
        path.file_stem().is_some_and(|n| n == "__init__").then(|| path.parent().map(SystemPath::to_path_buf))?
    };
    let whole = |name: &str| {
        let (package, last) = name.rsplit_once('.')?;
        Some(inside(package)?.join(last))
    };
    let alias = above.iter().find_map(|n| if let AnyNodeRef::Alias(a) = n { Some(a.name.as_str()) } else { None });
    let path = above.iter().find_map(|n| if let AnyNodeRef::StmtImportFrom(i) = n { Some(*i) } else { None }).map_or_else(
        || whole(alias?),
        |i| {
            let folder = || text::disk_path(db, file)?.ancestors().nth(i.level as usize).map(SystemPath::to_path_buf);
            match (&i.module, i.level) {
                // `from . import _version`, `from package import _version`.
                (None, _) => Some(folder()?.join(alias?)),
                (Some(m), 0) => match (whole(m), alias) {
                    (Some(path), _) if !path.as_std_path().is_dir() && !path.with_extension("py").as_std_path().exists() => Some(path),
                    (_, Some(alias)) => Some(inside(m)?.join(alias)),
                    _ => None,
                },
                (Some(m), _) => Some(folder()?.join(m.replace('.', "/"))),
            }
        },
    );
    let Some(path) = path.map(|p| SystemPathBuf::from(format!("{p}.py"))) else { return false };
    let root = db.project().root(db);
    if path.as_std_path().exists() || !path.starts_with(root) {
        return false;
    }
    // A project may itself live under an ignored directory of an unrelated
    // checkout, for example a generated test fixture inside target/.
    for folder in path.ancestors().skip(1).take_while(|folder| folder.starts_with(root)) {
        let says = |name: &str| std::fs::read_to_string(folder.join(name).as_std_path()).ok();
        let own = path.strip_prefix(folder).map(|p| if cfg!(windows) { p.as_str().replace('\\', "/") } else { p.as_str().to_string() }).unwrap_or_default();
        if ["pyproject.toml", "setup.cfg", "setup.py"].iter().filter_map(|n| says(n)).any(|t| own.contains('/') && t.contains(&own)) {
            return true;
        }
        let list = folder.join(".gitignore");
        if list.as_std_path().is_file() {
            let (list, _) = ignore::gitignore::Gitignore::new(list.as_std_path());
            if list.matched_path_or_any_parents(path.as_std_path(), false).is_ignore() {
                return true;
            }
        }
        if folder.join(".git").as_std_path().exists() {
            break;
        }
    }
    false
}

/// Why a module isn't found, to stand behind "Cannot resolve imported module".
pub fn why_missing(db: &ProjectDatabase, file: File, range: TextRange) -> String {
    if is_written_later(db, file, range) {
        return ": the build writes this file, and it isn't there yet".to_string();
    }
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
        && !is_only_a_folder(db, file, there)
    {
        return if top == module { String::new() } else { format!(": `{top}` is there, and has no such part") };
    }
    let package = package_of(top);
    match wanted_by(packages::home(db, file).as_std_path(), &package).or_else(|| wanted_by(db.project().root(db).as_std_path(), &package)) {
        Some(list) => format!(": {package} is in {list}, and isn't installed"),
        None if has_module(db, top) => format!(": the project has a `{top}`, in a folder where Python doesn't look for modules"),
        None if has_nothing_installed(db, file) => ": it isn't installed, and this project has no environment here".to_string(),
        None => ": it isn't installed".to_string(),
    }
}

/// Whether the project names the package of this module anywhere.
pub fn is_wanted(db: &ProjectDatabase, top: &str) -> bool {
    is_mentioned_in_project(db, &package_of(top))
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
        && !is_only_a_folder(db, file, there)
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

/// Whether the project names packages that it needs, and has no environment that could hold them. Then
/// nobody can tell which other packages come with those.
fn has_nothing_installed(db: &ProjectDatabase, file: File) -> bool {
    let (root, home) = (db.project().root(db).as_std_path(), packages::home(db, file).as_std_path());
    if env::chosen(root).is_some() || env::own(home).is_some() {
        return false;
    }
    let names_some = |f: &PathBuf| {
        let is_list = f.to_string_lossy().contains("requirements") || f.file_name().is_some_and(|n| n == "Pipfile");
        std::fs::read_to_string(f).is_ok_and(|t| if is_list { t.lines().any(|l| l.starts_with(|c: char| c.is_alphanumeric())) } else { ["dependencies", "install_requires", "requires-dist"].iter().any(|w| t.contains(w)) })
    };
    [root, home].iter().flat_map(|f| package_lists(f)).any(|f| names_some(&f))
}

/// Whether the first part of the imported name is there, or it starts with a dot.
fn is_of_project(db: &ProjectDatabase, file: File, range: TextRange) -> bool {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let model = SemanticModel::new(db, program);
    let is_there = |name: &str| model.resolve_module(Some(name.split('.').next().unwrap_or("")), 0).is_some();
    ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) => Some(i.level > 0 || i.module.as_ref().is_some_and(|m| is_there(m.as_str()))),
        AnyNodeRef::Alias(a) => Some(is_there(a.name.as_str())),
        _ => None,
    }).unwrap_or(false)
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
    // Matplotlib keeps what `_macos` is built from in `src/macos`.
    let is_beside = || name.starts_with('_') && {
        let sources = ignore::WalkBuilder::new(db.project().root(db).as_std_path().join("src")).max_depth(Some(3)).build();
        sources.flatten().any(|f| f.file_type().is_some_and(|t| t.is_dir()) && is_compiled(f.path(), name))
    };
    folder.is_some_and(|folder| is_compiled(&folder, name)) || is_beside()
}

/// Whether a folder has the module `name` as a program library, or as what one is built from.
fn is_compiled(folder: &Path, name: &str) -> bool {
    let is_it = |file: &str| {
        file.strip_prefix(name).and_then(|rest| rest.strip_prefix('.')).is_some_and(|rest| {
            rest.split('.').any(|e| matches!(e, "so" | "pyd" | "dll" | "dylib" | "pyx" | "pxd" | "c" | "m" | "mm" | "cpp" | "cc" | "cxx" | "rs"))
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
    !is_known_module(db, module, member) || is_compiled_in(db, module, member) || is_beside_a_package(db, file, module)
}

/// The name of a package that a folder of the project hides: `from celery import Celery` in
/// `examples/celery/app.py`, where celery isn't installed.
pub fn hidden_by_a_folder(db: &ProjectDatabase, file: File, range: TextRange) -> Option<String> {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let module = ancestors(parsed.syntax().into(), range).iter().find_map(|n| match n {
        AnyNodeRef::StmtImportFrom(i) if i.level == 0 => i.module.as_ref().map(ToString::to_string),
        _ => None,
    })?;
    let there = SemanticModel::new(db, program).resolve_module(Some(&module), 0)?;
    let top = module.split('.').next().unwrap_or(&module);
    (there.file(db).is_none() && is_beside_a_package(db, file, there)).then(|| package_of(top))
}

/// Whether nothing but a folder has this name, which says little: `examples/celery` makes no
/// package `celery`, and `google` belongs to many packages.
fn is_only_a_folder(db: &ProjectDatabase, file: File, module: Module<'_>) -> bool {
    module.file(db).is_none() || is_beside_a_package(db, file, module)
}

/// Whether a folder of the project hides a package that the project needs, for one who starts from
/// next to it: `examples/pydantic`.
fn is_beside_a_package(db: &ProjectDatabase, file: File, module: Module<'_>) -> bool {
    let root = module.file(db).map_or_else(|| db.project().root(db), |f| packages::home(db, f));
    let name = module.name(db).as_str();
    let top = name.split('.').next().unwrap_or(name);
    let Some(path) = module.file(db).and_then(|f| text::disk_path(db, f)) else {
        // `from celery import Celery` in `examples/celery/app.py`, a folder without `__init__.py`.
        return text::disk_path(db, file).is_some_and(|p| p.ancestors().skip(1).any(|p| p.file_name() == Some(top)));
    };
    let Some(folder) = path.ancestors().find(|p| p.file_stem() == Some(top)).and_then(|p| p.parent()) else { return false };
    if folder == root || *folder == *root.join("src") {
        return false;
    }
    // `import faiss` in `shop/stores/faiss/base.py` means another `faiss` than the folder it is in.
    let is_inside = || text::disk_path(db, file).is_some_and(|p| p.starts_with(folder.join(top))) && !moving::roots(db, file).iter().any(|r| **r == *folder);
    let package = package_of(top);
    is_inside() || is_mentioned_in_project(db, &package) || lists_package(&package_lists(packages::home(db, file).as_std_path()), &package)
}

/// Whether everything in a module can be seen, so that what it lacks is not there.
fn is_known_module(db: &ProjectDatabase, module: Module<'_>, member: &str) -> bool {
    let (Some(path), Some(source)) = (module.search_path(db), module.file(db)) else { return false };
    if path.is_standard_library() {
        // Read as an older Python than the one that runs it.
        if runs_newer(db, source) && defines(source_text(db, source).as_str(), member) {
            return false;
        }
        // It has all of `termios`, which its stub doesn't say.
        if module.name(db).as_str() == "tty" {
            return false;
        }
        return !member.starts_with('_') && !certainty::real_source_has(db, db.program_file(source), member);
    }
    let text = source_text(db, source);
    let is_quoted = [format!("'{member}'"), format!("\"{member}\"")].iter().any(|q| text.as_str().contains(q));
    path.is_first_party() && !source.is_stub(db) && !makes_names(text.as_str()) && !is_quoted
}

/// Whether a stub has the name for some version of Python, itself or in `__all__`.
fn defines(stub: &str, name: &str) -> bool {
    let quoted = format!("\"{name}\"");
    stub.contains(&quoted) || stub.lines().any(|l| {
        let l = l.trim_start().trim_start_matches("async ").trim_start_matches("def ").trim_start_matches("class ");
        l.strip_prefix(name).is_some_and(|rest| rest.starts_with(['(', ':', '[']) || rest.starts_with(" =") || rest.starts_with(" as "))
    })
}

fn makes_names(source: &str) -> bool {
    ["def __getattr__", "globals()", "vars()", "sys.modules", "exec("].iter().any(|t| source.contains(t))
}

/// Whether the missing attribute is one of a value that is written there, such as `[1].wrong`.
pub fn is_on_exact_object(db: &ProjectDatabase, file: File, d: &Diagnostic) -> bool {
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let attribute = ancestors(parsed.syntax().into(), d.range().unwrap_or_default()).into_iter().find_map(|n| if let AnyNodeRef::ExprAttribute(a) = n { Some(a) } else { None });
    attribute.is_some_and(|a| a.value.is_literal_expr() || certainty::is_display(&a.value))
}

/// What only a mock has, which stands in for anything in tests.
const OF_MOCKS: &[&str] = &[
    "assert_called", "assert_called_once", "assert_called_with", "assert_called_once_with", "assert_any_call", "assert_has_calls", "assert_not_called",
    "assert_awaited", "assert_awaited_once", "assert_awaited_with", "assert_awaited_once_with", "assert_any_await", "assert_has_awaits", "assert_not_awaited",
    "call_args", "call_args_list", "call_count", "called", "method_calls", "mock_calls", "await_count", "await_args", "await_args_list",
    "return_value", "side_effect", "reset_mock", "configure_mock", "mock_add_spec",
];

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
    if is_never_evaluated(db, file, range) || OF_MOCKS.contains(&name) {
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
        // `monkeypatch.setattr(time, "freeze", …)`, or a class of the project that stands in for one of the module.
        let whole = format!("{}.{name}", module.name(db).as_str());
        let is_put_there = |name: &str| together(db).given.contains(name);
        if is_put_there(name) || is_put_there(&whole) || !own && together(db).classes.contains(name) {
            return false;
        }
        // A submodule that something else has to import, or a name that other code puts there.
        let elsewhere = own && (is_named(db, name, true) || model.resolve_module(Some(&format!("{}.{name}", module.name(db))), 0).is_some());
        return !elsewhere && !is_beside_a_package(db, file, module) && !is_for_a_version(db, file, range) && is_known_module(db, module, name);
    }
    // Nobody can give `[1]` an attribute.
    let is_display = attribute.value.is_literal_expr() || certainty::is_display(&attribute.value);
    if !is_display && is_named(db, name, true) {
        return false;
    }
    // Libraries can make attributes in ways no stub knows. What the project's own classes and the
    // standard library have is known.
    if says_other_than_it_gives(&model, parsed.syntax(), &attribute.value) || certainty::is_kept_by_descriptor(&model, &attribute.value, name) {
        return false;
    }
    if matches!(&*attribute.value, Expr::Call(c) if sure::is_wrapped(db, &model, &c.func)) {
        return false;
    }
    // A function whose call was forgotten: nothing in the project gives anything this name.
    if certainty::is_function(&model, &attribute.value) {
        return attribute.ctx.is_load() && !name.starts_with("__") && !together(db).given.contains(name);
    }
    match certainty::receiver(&model, &attribute.value, &attribute.attr) {
        Receiver::Known => !may_be_of_a_subclass(db, &model, attribute),
        // A mixin uses what the classes it is mixed into have. Only tests have `self.assertEqual`.
        Receiver::SelfOf(_) if name.starts_with("assert") => false,
        Receiver::SelfOf(class) => {
            !source_text(db, file).as_str().contains("setattr(") && !has_other_relatives(db, class) && !is_for_subclasses(db, file, &attribute.value, class)
        }
        Receiver::Unknown => false,
    }
}

/// Whether nothing in the project makes or extends a class that is there to be extended, as in a
/// library. Its methods use what subclasses have.
fn is_for_subclasses(db: &ProjectDatabase, file: File, inside: &Expr, class: &str) -> bool {
    if file.path(db).as_str().split(['/', '\\']).any(|part| ["_vendor", "vendor", "vendored", "_vendored", "third_party", "extern"].contains(&part)) {
        return true;
    }
    if is_named(db, class, false) {
        return false;
    }
    let parsed = parsed_module(db, db.program_file(file).python_file(db)).load(db);
    let above = ancestors(parsed.syntax().into(), inside.range());
    let Some(own) = above.iter().find_map(|n| if let AnyNodeRef::StmtClassDef(c) = n { Some(c.range()) } else { None }) else { return false };
    let text = source_text(db, file).as_str()[own].to_lowercase();
    ["subclass", "overrid", "notimplementederror", "inherit", "derived class"].iter().any(|w| text.contains(w))
        && !db.project().files(db).iter().any(|f| {
            let source = source_text(db, f);
            let source = source.as_str();
            source.matches(&format!("{class}(")).count() > source.matches(&format!("class {class}(")).count()
        })
}

/// Whether a value comes from a function of the project whose annotation promises a type and whose
/// code gives something that nobody can tell the type of: `def print(…) -> str: return handler(…)`.
fn says_other_than_it_gives(model: &SemanticModel, module: &ast::ModModule, value: &Expr) -> bool {
    match value {
        Expr::Call(c) => certainty::gives(model, c) != Some(certainty::Gives::Later) && certainty::gives_anything(model, &c.func),
        // `{name: None}`, filled later.
        Expr::Subscript(_) => value.inferred_type(model).is_some_and(|t| t.is_none(model.db())),
        // Each value that the function, or else the file, gives the variable.
        Expr::Name(n) => {
            let above = ancestors(module.into(), value.range());
            let function = above.iter().rev().find_map(|a| if let AnyNodeRef::StmtFunctionDef(f) = a { Some(*f) } else { None });
            let mut found = Assigned { name: &n.id, calls: Vec::new(), is_set: false, is_open: false, model };
            walk_body(&mut found, function.map_or(&module.body, |f| &f.body));
            // `path = Path(path)`, where `path: str` is what the function takes.
            let is_typed = function.is_some_and(|f| f.parameters.iter().any(|p| p.name().id == n.id && p.annotation().is_some()));
            let is_enum = || certainty::classes(model, value).into_iter().flatten().flatten().any(|(_, class)| class == "Enum");
            found.is_open || is_typed && (found.is_set || is_enum()) || found.calls.iter().any(|c| certainty::gives_anything(model, &c.func))
        }
        _ => false,
    }
}

/// The calls whose results a variable gets.
struct Assigned<'a> {
    name: &'a Name,
    calls: Vec<&'a ast::ExprCall>,
    is_set: bool,
    /// Whether it has a type that can't be told.
    is_open: bool,
    model: &'a SemanticModel<'a>,
}

impl<'a> SourceOrderVisitor<'a> for Assigned<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        let is_it = |t: &Expr| matches!(t, Expr::Name(n) if n.id == *self.name);
        let from = match node {
            AnyNodeRef::StmtAssign(a) if a.targets.iter().any(is_it) => &*a.value,
            // `data: Data = api.get()`, where nobody knows what `Data` is.
            AnyNodeRef::StmtAnnAssign(a) if is_it(&a.target) && matches!(a.annotation.inferred_type(self.model), Some(Type::Dynamic(_))) => {
                self.is_open = true;
                return TraversalSignal::Traverse;
            }
            AnyNodeRef::StmtFor(f) if is_it(&f.target) => &*f.iter,
            AnyNodeRef::Comprehension(c) if is_it(&c.target) => &c.iter,
            _ => return TraversalSignal::Traverse,
        };
        self.is_set = true;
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
    // A display has no subclass.
    if attribute.value.is_literal_expr() || certainty::is_display(&attribute.value) {
        return false;
    }
    // What a class makes when it is called is of this class.
    if let Expr::Call(c) = &*attribute.value
        && certainty::callee(model, &c.func).is_some_and(|c| c.is_class)
    {
        return false;
    }
    certainty::classes(model, &attribute.value).into_iter().flatten().filter_map(|all| all.first().copied()).any(|(file, class)| {
        let source = source_text(db, file);
        // These say what an object can do, not what it is.
        if file.is_stub(db) && file.path(db).as_str().rsplit(['/', '\\']).next().is_some_and(|f| ["typing.pyi", "typing_extensions.pyi", "io.pyi", "_io.pyi", "abc.pyi", "_collections_abc.pyi", "numbers.pyi"].contains(&f)) {
            return !matches!(class.as_str(), "StringIO" | "BytesIO" | "TextIOWrapper" | "BufferedReader" | "BufferedWriter");
        }
        let is_base = |l: &str| l.starts_with("class ") && l.split_once('(').is_some_and(|(_, bases)| is_among(bases, class));
        file.is_stub(db) && text::has_word(source.as_str(), name) && source.as_str().lines().any(is_base)
            || !file.is_stub(db) && is_defined_again(db, name) && !subclasses(db, class).is_empty()
    })
}

/// Whether a class is one of the bases, and not only between brackets: `str(Sequence[str])`.
fn is_among(bases: &str, class: &str) -> bool {
    let mut depth = 0;
    let own: String = bases.chars().filter(|c| {
        depth += i32::from(*c == '[') - i32::from(*c == ']');
        depth == 0
    }).collect();
    text::has_word(&own, class)
}

/// Whether a call goes to one function or class that is written as it is called.
fn is_plain_call(db: &ProjectDatabase, file: File, range: TextRange, d: &Diagnostic) -> bool {
    // `BaseExceptionGroup.__new__` leaves to `__init__` what it doesn't know.
    if d.id().as_str() == "unknown-argument" && d.headline_message().to_string().contains("ExceptionGroup.__new__") {
        return false;
    }
    let mut words = d.headline_message().to_string() + &d.concise_message().to_str();
    d.sub_diagnostics().iter().for_each(|sub| words += &sub.concise_message().to_str());
    // One of several functions, or what `partial` keeps for later.
    let is_open = words.contains("Union variant") || words.contains("any set of parameters") || words.contains("class `partial`");
    let is_of_object = words.contains("object.__init__") || words.contains("object.__new__");
    if is_open {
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
    // `super().__init__(*args)` in a mixin, and classes that a library builds.
    if is_of_object {
        let is_put_there = together(db).given.contains(format!("{}.__init__", callee.name).as_str());
        if !callee.is_class || is_put_there || !certainty::takes_nothing(&model, &call.func) {
            return false;
        }
    }
    // `if is_windows():`, where the module has another function of this name.
    if is_for_a_version(db, file, range) {
        return false;
    }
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
    // `**options: Unpack[Options]`: Python looks at none of the names.
    if matches!(d.id().as_str(), "missing-argument" | "unknown-argument") {
        let declared = d.sub_diagnostics().iter().flat_map(|s| s.annotations()).map(|a| a.get_span().expect_ty_file());
        if declared.chain([callee.file]).any(|f| source_text(db, f).as_str().lines().any(|l| l.contains("**") && l.contains("Unpack["))) {
            return false;
        }
    }
    if let Expr::Attribute(a) = &*call.func
        && says_other_than_it_gives(&model, parsed.syntax(), &a.value)
    {
        return false;
    }
    // Functions of the standard library that take `**options` and hand them on, which the stub doesn't say.
    if d.id().as_str() == "unknown-argument" && callee.file.is_stub(db) && (callee.file.path(db).as_str().contains("/tkinter/") || certainty::real_source_has(db, db.program_file(callee.file), "**")) {
        let named = words.split('`').nth(1).unwrap_or("");
        // Tkinter is often not installed, so there is nothing to look at.
        if callee.file.path(db).as_str().contains("/tkinter/") || certainty::real_function_takes_any(db, db.program_file(callee.file), callee.name, named) {
            return false;
        }
    }
    // `method = staticmethod(method)` below it.
    let again = format!("{} = ", callee.name);
    let is_replaced = !callee.file.is_stub(db) && source.lines().any(|l| l.trim_start().starts_with(&again))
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
        for (sub, others) in subclasses(db, &name) {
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
fn subclasses(db: &ProjectDatabase, base: &str) -> Vec<(Name, Vec<Name>)> {
    let of = |(file, n, is_alias): &(File, usize, bool)| {
        let (class, bases) = &names(db, db.program_file(*file)).classes_with_bases[*n];
        (!is_alias).then(|| (class.clone(), bases.iter().filter(|b| *b != base).cloned().collect()))
    };
    together(db).by_base.get(base).into_iter().flatten().filter_map(of).collect()
}

/// Classes of the project that name this one as a base, whatever it is called there.
pub fn named_as_base(db: &ProjectDatabase, base: &str) -> Vec<(File, String)> {
    let class = |file: File, n: usize| names(db, db.program_file(file)).classes_with_bases[n].0.to_string();
    let mut out: Vec<(File, String)> = together(db).by_base.get(base).into_iter().flatten().map(|(f, n, _)| (*f, class(*f, *n))).collect();
    out.dedup();
    out
}

/// What `names` says of all files. Projects have ten thousand classes, so nobody looks through all files for each.
#[derive(Default, PartialEq, Eq)]
struct Together {
    /// By the name of a base: the file, the number of the class there, and whether the file calls the base something else.
    by_base: FxHashMap<Name, Vec<(File, usize, bool)>>,
    classes: FxHashSet<Name>,
    /// Methods defined more than once.
    repeated: FxHashSet<Name>,
    given: FxHashSet<Name>,
    globals: FxHashSet<Name>,
}

#[salsa::tracked(returns(ref))]
fn together(db: &dyn Db) -> Together {
    let mut all = Together::default();
    let mut once: FxHashSet<&Name> = FxHashSet::default();
    // A file can take the other name from elsewhere: `oracle.NVARCHAR2` for `NVARCHAR2 = NVARCHAR`.
    let mut aliases: FxHashMap<&Name, Vec<&Name>> = FxHashMap::default();
    for f in &db.project().files(db) {
        for (alias, of) in names(db, db.program_file(f)).aliases.iter().filter(|(alias, of)| alias != of) {
            let all = aliases.entry(alias).or_default();
            if !all.contains(&of) {
                all.push(of);
            }
        }
    }
    for f in &db.project().files(db) {
        let names = names(db, db.program_file(f));
        for (n, (class, bases)) in names.classes_with_bases.iter().enumerate() {
            all.classes.insert(class.clone());
            for b in bases {
                all.by_base.entry(b.clone()).or_default().push((f, n, false));
                let mut open: Vec<&Name> = vec![b];
                let mut i = 0;
                while i < open.len() {
                    let more: Vec<&Name> = aliases.get(open[i]).into_iter().flatten().filter(|n| !open.contains(n)).copied().collect();
                    open.extend(more);
                    i += 1;
                }
                for of in &open[1..] {
                    all.by_base.entry((*of).clone()).or_default().push((f, n, true));
                }
            }
        }
        all.repeated.extend(names.functions.iter().filter(|n| !once.insert(n)).cloned());
        all.given.extend(names.given.iter().cloned());
        all.globals.extend(names.globals.iter().cloned());
    }
    all
}

pub fn is_defined_again(db: &ProjectDatabase, name: &str) -> bool {
    together(db).repeated.contains(name)
}

pub fn prepare(db: &ProjectDatabase, file: File) {
    names(db, db.program_file(file));
}

/// The modules that a file may import, by full name; more than there are, as `from a import b` names two.
pub fn imported(db: &ProjectDatabase, file: File) -> &[(u32, Name)] {
    &names(db, db.program_file(file)).imports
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
    /// What `setattr(object, "name", …)` names.
    given: FxHashSet<Name>,
    /// `function.__globals__["name"] = …`.
    globals: FxHashSet<Name>,
    /// Methods, one entry for each time they are defined.
    functions: Vec<Name>,
    /// What it imports: the number of dots, and the name after them.
    imports: Vec<(u32, Name)>,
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
            AnyNodeRef::StmtImport(i) => self.imports.extend(i.names.iter().map(|n| (0, n.name.id.clone()))),
            AnyNodeRef::StmtImportFrom(i) => {
                let from = i.module.as_ref().map_or("", |m| m.as_str());
                let dot = if from.is_empty() { "" } else { "." };
                self.imports.push((i.level, Name::new(from)));
                self.imports.extend(i.names.iter().map(|n| (i.level, Name::new(format!("{from}{dot}{}", n.name)))));
            }
            AnyNodeRef::Alias(a) => self.aliases.extend(a.asname.as_ref().map(|n| (n.id.clone(), a.name.id.clone()))),
            AnyNodeRef::StmtAssign(a) => {
                if let ([Expr::Name(n)], Expr::Name(ast::ExprName { id: of, .. }) | Expr::Attribute(ast::ExprAttribute { attr: ast::Identifier { id: of, .. }, .. })) = (a.targets.as_slice(), &*a.value)
                    && of.starts_with(char::is_uppercase)
                {
                    self.aliases.push((n.id.clone(), of.clone()));
                }
            }
            AnyNodeRef::ExprSubscript(ast::ExprSubscript { value, slice, ctx: ast::ExprContext::Store, .. }) => {
                if let (Expr::Attribute(a), Expr::StringLiteral(s)) = (&**value, &**slice)
                    && matches!(a.attr.as_str(), "__globals__" | "f_globals")
                {
                    self.globals.insert(Name::new(s.value.to_str()));
                }
            }
            AnyNodeRef::ExprAttribute(a) if !a.ctx.is_load() => {
                self.attributes.insert(a.attr.id.clone());
                // `logging.TRACE = 5`.
                if let Expr::Name(n) = &*a.value
                    && !matches!(n.id.as_str(), "self" | "cls")
                {
                    self.given.insert(Name::new(format!("{}.{}", n.id, a.attr)));
                }
            }
            AnyNodeRef::ExprName(n) if self.classes > 0 && !n.ctx.is_load() => _ = self.attributes.insert(n.id.clone()),
            AnyNodeRef::Keyword(k) => self.attributes.extend(k.arg.as_ref().map(|a| a.id.clone())),
            AnyNodeRef::ExprCall(c) if matches!(&*c.func, Expr::Name(ast::ExprName { id, .. }) | Expr::Attribute(ast::ExprAttribute { attr: ast::Identifier { id, .. }, .. }) if id == "setattr") => {
                self.given.extend(c.arguments.args.iter().filter_map(|a| if let Expr::StringLiteral(s) = a { Some(Name::new(s.value.to_str())) } else { None }));
            }
            // `setattr`, `__slots__`, `namedtuple`, `type(…)`.
            AnyNodeRef::ExprStringLiteral(s) => {
                let s = s.value.to_str();
                if s.len() < 200 && s.chars().all(|c| c == '_' || c.is_alphanumeric() || c.is_whitespace() || matches!(c, ',' | '.')) {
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

/// What `names` found, by path. Databases that check parts of a large project share it.
type Found = FxHashMap<String, (FileRevision, Arc<Names>)>;
static FOUND: LazyLock<Mutex<Found>> = LazyLock::new(Mutex::default);

#[salsa::tracked(returns(ref))]
fn names(db: &dyn Db, file: ProgramFile<'_>) -> Arc<Names> {
    let own = file.file(db);
    let (path, revision) = (own.path(db).as_str().to_string(), own.revision(db));
    if let Some((_, names)) = FOUND.lock().unwrap().get(&path).filter(|(r, _)| *r == revision) {
        return names.clone();
    }
    let parsed = parsed_module(db, file.python_file(db));
    let module = parsed.load_then_clear_on_drop(db);
    let mut names = Names::default();
    walk_body(&mut names, &module.syntax().body);
    let names = Arc::new(names);
    FOUND.lock().unwrap().insert(path, (revision, names.clone()));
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
