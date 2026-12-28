//! semadex: evaluates what the interpreter in `evaluator.rs` can't in Kotlin code: lambdas, `when`, extension
//! functions, string templates, assignments and the rest of the language.
//!
//! The text becomes a function that is written into a copy of the source file, in front of the statement where the
//! program stands. So the compiler knows the types of all variables there, and the text means what it would mean in
//! the program. Kotlin's own compiler, which the build has downloaded, compiles that copy. Only the class of the
//! function is loaded into the program, and its fields get the variables that it uses.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
};

use anyhow::{bail, Context};
use tree_sitter::{Node, Tree};

use crate::{
    agent::{is_marker, java_from_kotlin},
    class_patch::{link_source, ClassFile},
    compiled::{work_folder, Key},
    evaluator::{is_subtype, outer_instances, Cx, Val},
    jdwp::{Invoke, Value, Variable},
    session::Session,
    smap,
    sources::{read_lossy, relative_source_path, FoundSource},
    variables::find_field,
};

const REF: &str = "Lkotlin/jvm/internal/Ref$";

/// A loaded class whose `invoke` evaluates a text in one place of the program.
#[derive(Debug)]
pub(crate) struct CompiledKotlin {
    class: u64,
    constructor: u64,
    /// The types of what the constructor takes.
    takes: Vec<String>,
    invoke: u64,
    fields: Vec<Captured>,
}

#[derive(Debug, Clone)]
struct Captured {
    field: u64,
    /// `$count`, `this$0`, `$this_apply`
    name: String,
    signature: String,
}

fn parse(text: &str) -> Option<Tree> {
    let mut parser = tree_sitter::Parser::new();
    (parser.set_language(&brokk_tree_sitter_kotlin::LANGUAGE.into())).ok()?;
    parser.parse(text, None)
}

fn descendants(root: Node<'_>) -> Vec<Node<'_>> {
    let mut all = vec![root];
    let mut at = 0;
    while at < all.len() {
        let node = all[at];
        all.extend(children(node));
        at += 1;
    }
    all
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    let is_code = |n: &Node| !matches!(n.kind(), "line_comment" | "multiline_comment" | "comment");
    node.named_children(&mut cursor).filter(is_code).collect()
}

/// The first and the last line, from 1, of all that can be a class of its own in the class files.
pub(crate) fn class_bodies(text: &str) -> Vec<(i32, i32)> {
    const KINDS: [&str; 3] = ["class_body", "enum_class_body", "lambda_literal"];
    let Some(tree) = parse(text) else {
        return Vec::new();
    };
    (descendants(tree.root_node()).into_iter())
        .filter(|n| KINDS.contains(&n.kind()))
        .map(|n| {
            (
                n.start_position().row as i32 + 1,
                n.end_position().row as i32 + 1,
            )
        })
        .collect()
}

/// Whether the interpreter would not do, or could do something else than Kotlin does.
pub(crate) fn needs_compiler(text: &str) -> bool {
    const BEFORE: &str = "fun e() {\n";
    let source = format!("{BEFORE}{text}\n}}");
    let Some(tree) = parse(&source) else {
        return true;
    };
    if tree.root_node().has_error() || text.contains("\"\"\"") || text.contains("this@") {
        return true;
    }
    let mut calls = 0;
    let mut has_character = false;
    let mut has_sum = false;
    let all = descendants(tree.root_node());
    for node in all.iter().filter(|n| n.start_byte() >= BEFORE.len()) {
        match node.kind() {
            "statements" if children(*node).len() == 1 => {}
            "call_expression" => calls += 1,
            "character_literal" => has_character = true,
            "additive_expression" => has_sum = true,
            "string_literal" => {
                // `"$name"`
                if text_of(&source, *node).contains('$') {
                    return true;
                }
            }
            "simple_identifier"
            | "navigation_expression"
            | "navigation_suffix"
            | "call_suffix"
            | "value_arguments"
            | "value_argument"
            | "indexing_expression"
            | "indexing_suffix"
            | "integer_literal"
            | "long_literal"
            | "real_literal"
            | "boolean_literal"
            | "hex_literal"
            | "null_literal"
            | "string_content"
            | "character_escape_seq"
            | "multiplicative_expression"
            | "comparison_expression"
            | "equality_expression"
            | "conjunction_expression"
            | "disjunction_expression"
            | "parenthesized_expression"
            | "prefix_expression"
            | "postfix_expression"
            | "user_type"
            | "type_identifier"
            | "this_expression" => {}
            // `in` is one too.
            "check_expression" if text_of(&source, *node).contains(" is ") => {}
            _ => return true,
        }
    }
    calls > 1 || (has_character && has_sum)
}

fn text_of<'a>(source: &'a str, node: Node) -> &'a str {
    &source[node.byte_range()]
}

/// Where the function with the text goes in the source file.
#[derive(Debug, PartialEq, Eq)]
enum Spot {
    /// In front of a statement.
    Before(usize),
    /// Around an expression that is not in a block, such as the one of `if (a) b()`.
    Around(usize, usize),
    /// Around that of `fun f() = g()`, in a copy of the function: its type comes from the
    /// expression, which could not call the function itself then.
    Copy {
        function: (usize, usize),
        name: (usize, usize),
        expression: (usize, usize),
    },
}

/// What is known about the code that runs.
#[derive(Debug, Default)]
struct Running {
    /// It is the code of a lambda that is a method of its own.
    in_lambda: bool,
    /// The functions whose lambdas run and were copied to where they are used: `map`, `forEach`.
    copied_into: Vec<String>,
    variables: Vec<String>,
}

/// `line` counts from 0.
fn spot(source: &str, root: Node, line: usize, running: &Running) -> Option<Spot> {
    let covers = |n: &Node| n.start_position().row <= line && line <= n.end_position().row;
    let mut spots: Vec<(Node, Spot)> = Vec::new();
    for node in descendants(root).into_iter().filter(covers) {
        let inside = children(node);
        match node.kind() {
            "statements" => {
                let at = inside
                    .iter()
                    .find(|n| covers(n))
                    .or_else(|| inside.iter().find(|n| n.start_position().row > line));
                if let Some(at) = at {
                    spots.push((*at, Spot::Before(at.start_byte())));
                }
            }
            "function_body" | "control_structure_body" => {
                let body = inside.first().filter(|n| n.kind() != "statements");
                let body = body.filter(|b| covers(b) && b.end_byte() == node.end_byte());
                let Some(body) = body.copied() else {
                    continue;
                };
                let range = |n: Node| (n.start_byte(), n.end_byte());
                let function = (node.parent()).filter(|p| {
                    // Without a type behind the parameters.
                    let inside = children(*p);
                    let types = inside
                        .iter()
                        .position(|n| n.kind() == "function_value_parameters");
                    p.kind() == "function_declaration"
                        && types.is_some_and(|at| inside.get(at + 1) == Some(&node))
                });
                let name = function.and_then(|f| {
                    let mut inside = children(f).into_iter();
                    inside.find(|n| n.kind() == "simple_identifier")
                });
                let spot = match (function, name) {
                    (Some(function), Some(name)) => Spot::Copy {
                        function: range(function),
                        name: range(name),
                        expression: range(body),
                    },
                    _ => Spot::Around(body.start_byte(), body.end_byte()),
                };
                spots.push((body, spot));
            }
            "property_declaration" => {
                let is_member = (node.parent())
                    .is_some_and(|p| matches!(p.kind(), "class_body" | "source_file"));
                let mut cursor = node.walk();
                let has_value = node.children(&mut cursor).any(|n| n.kind() == "=");
                let value = inside.iter().rfind(|n| covers(n));
                if let (true, true, Some(value)) = (is_member, has_value, value) {
                    spots.push((*value, Spot::Around(value.start_byte(), value.end_byte())));
                }
            }
            _ => {}
        }
    }
    // The closing `}` of a block without a statement on that line.
    if spots.is_empty() {
        return None;
    }
    // The inner ones first.
    spots
        .sort_by_key(|(n, _)| std::cmp::Reverse((n.start_byte(), std::cmp::Reverse(n.end_byte()))));
    let runs = |node: &Node| {
        let mut around = std::iter::successors(node.parent(), |n| n.parent());
        let lambda = around.find(|n| {
            matches!(
                n.kind(),
                "lambda_literal" | "anonymous_function" | "function_declaration"
            )
        });
        let Some(lambda) = lambda.filter(|n| n.kind() != "function_declaration") else {
            return true;
        };
        if lambda.start_position().row < line && node.start_position().row == line {
            return true;
        }
        // The lambda starts on the same line as the code that it is passed to.
        let parameters = (children(lambda).into_iter())
            .filter(|n| matches!(n.kind(), "lambda_parameters" | "function_value_parameters"))
            .flat_map(descendants)
            .filter(|n| matches!(n.kind(), "variable_declaration" | "parameter"))
            .filter_map(|n| children(n).first().map(|n| text_of(source, *n).to_owned()));
        let known = |name: &String| name == "_" || running.variables.contains(name);
        let called = std::iter::successors(lambda.parent(), |n| n.parent())
            .find(|n| n.kind() == "call_expression")
            .and_then(|n| children(n).first().copied())
            .map(|n| {
                text_of(source, n)
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .trim()
            });
        let is_copied = called.is_some_and(|name| running.copied_into.iter().any(|c| c == name));
        (running.in_lambda || is_copied) && parameters.into_iter().all(|p| known(&p))
    };
    let at = spots.iter().position(|(n, _)| runs(n)).unwrap_or(0);
    Some(spots.swap_remove(at).1)
}

/// The statements that give the text its value. A declaration, an assignment or a loop has none.
fn body_of(text: &str) -> String {
    let source = format!("fun e() {{\n{text}\n}}");
    let has_value = parse(&source).is_none_or(|tree| {
        let statements = descendants(tree.root_node()).into_iter();
        let mut statements = statements.filter(|n| n.kind() == "statements");
        let last = statements.next().and_then(|n| children(n).pop());
        !last.is_some_and(|n| {
            let kind = n.kind();
            kind == "assignment" || kind.ends_with("declaration") || kind.ends_with("_statement")
        })
    });
    let end = if has_value { "" } else { "\nUnit" };
    format!("{text}{end}")
}

/// The source with the text in it, and the line (from 1) on which the text starts there. `bare`: other functions lose
/// their code, because some of it does not compile without a plugin of the compiler.
fn with_text(
    source: &str,
    root: Node,
    spot: &Spot,
    name: &str,
    text: &str,
    bare: bool,
) -> (String, usize) {
    let function = format!("val {name} = fun(): Any? = kotlin.run<Any?> {{\n");
    let body = format!("{}\n}};\n", body_of(text));
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let at = match *spot {
        Spot::Before(at) => {
            edits.push((at, at, format!("{function}{body}")));
            at
        }
        Spot::Around(at, end) => {
            let start = "kotlin.run { ";
            edits.push((at, at, format!("{start}{function}{body}")));
            edits.push((end, end, "\n}".to_owned()));
            at
        }
        Spot::Copy {
            function: whole,
            name: old,
            expression,
        } => {
            // `override fun` can't be there twice.
            let start = source[whole.0..old.0].split_whitespace();
            let start: Vec<&str> = start
                .filter(|word| !matches!(*word, "override" | "open" | "final" | "operator"))
                .collect();
            let start = start.join(" ");
            let space = if start.ends_with('.') { "" } else { " " };
            let copy = format!(
                "\n{start}{space}semadexCopy{}kotlin.run {{ {function}{body}{}\n}}\n",
                &source[old.1..expression.0],
                &source[expression.0..expression.1],
            );
            edits.push((whole.1, whole.1, copy));
            expression.0
        }
    };
    if bare {
        let mut last = 0;
        let mut bodies: Vec<Node> = (descendants(root).into_iter())
            .filter(|n| n.kind() == "function_body")
            .collect();
        bodies.sort_by_key(Node::start_byte);
        for node in bodies {
            let owner = node.parent();
            let header = owner.map_or("", |o| &source[o.start_byte()..node.start_byte()]);
            let code = text_of(source, node);
            let is_needed = (node.start_byte()..=node.end_byte()).contains(&at)
                || node.start_byte() < last
                || header.split_whitespace().any(|word| word == "inline")
                || !code.starts_with('{')
                || code.contains("contract");
            if !is_needed {
                last = node.end_byte();
                edits.push((node.start_byte(), last, "{ TODO() }".to_owned()));
            }
        }
    }
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    // Before the package: what is only a question of style or needs a permission does not matter here.
    let mut out = String::from("@file:Suppress(\"OPT_IN_USAGE_ERROR\", \"OPT_IN_USAGE\")\n");
    let mut from = 0;
    for (start, end, new) in edits {
        out.push_str(&source[from..start]);
        out.push_str(&new);
        from = end;
    }
    out.push_str(&source[from..]);
    let start = out.find(&function).unwrap_or(0) + function.len();
    let line = out[..start].matches('\n').count() + 1;
    (out, line)
}

/// The compiler as the jars that it needs, and its version.
struct Kotlinc {
    jars: Vec<PathBuf>,
    version: (u32, u32),
}

fn version_of(text: &str) -> Vec<u32> {
    let numbers = text.split(['.', '-']).map_while(|part| part.parse().ok());
    numbers.collect()
}

/// The folders of all versions of an artifact that Gradle or Maven has downloaded.
fn versions(group: &str, artifact: &str) -> Vec<(Vec<u32>, String, PathBuf)> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let home = home.map(PathBuf::from).unwrap_or_default();
    let gradle = std::env::var_os("GRADLE_USER_HOME").map(PathBuf::from);
    let gradle = gradle.unwrap_or_else(|| home.join(".gradle"));
    let folders = [
        (gradle.join("caches/modules-2/files-2.1")).join(group),
        (home.join(".m2/repository")).join(group.replace('.', "/")),
    ];
    let entries = folders
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder.join(artifact)).ok())
        .flatten()
        .flatten();
    let mut found: Vec<_> = entries
        .filter_map(|entry| {
            let version = entry.file_name().into_string().ok()?;
            let jar = format!("{artifact}-{version}.jar");
            let direct = entry.path().join(&jar);
            // Gradle has a folder for each hash.
            let hashed = || {
                let folders = std::fs::read_dir(entry.path()).ok()?.flatten();
                (folders.map(|f| f.path().join(&jar))).find(|jar| jar.is_file())
            };
            let jar = if direct.is_file() { direct } else { hashed()? };
            Some((version_of(&version), version, jar))
        })
        .collect();
    found.sort();
    found
}

impl Kotlinc {
    /// The compiler for a program with this version of the standard library: the same one, or the next newer one.
    fn find(library: &str) -> Option<Kotlinc> {
        const GROUP: &str = "org.jetbrains.kotlin";
        let wanted = version_of(library);
        for artifact in ["kotlin-compiler-embeddable", "kotlin-compiler"] {
            let compilers = versions(GROUP, artifact);
            let mut best: Vec<_> = compilers.iter().filter(|(v, ..)| *v >= wanted).collect();
            // A preview of the wanted version comes after it.
            best.sort_by_key(|(v, text, _)| (v.clone(), text != library, text.contains('-')));
            for (number, version, jar) in best.into_iter().chain(compilers.iter().rev()) {
                let same = |name: &str, group: &str, version: &str| {
                    let found = versions(group, name);
                    let exact = found.iter().find(|(_, v, _)| v == version);
                    // One that is newer than the compiler's library would not run with it.
                    let older = found
                        .iter()
                        .rfind(|(v, ..)| group != GROUP || *v <= *number);
                    exact.or(older).map(|(.., jar)| jar.clone())
                };
                let exact = |name: &str| {
                    let found = versions(GROUP, name);
                    let found = found.into_iter().find(|(_, v, _)| v == version);
                    found.map(|(.., jar)| jar)
                };
                let (Some(library), Some(runtime)) =
                    (exact("kotlin-stdlib"), exact("kotlin-script-runtime"))
                else {
                    continue;
                };
                let mut jars = vec![jar.clone(), library, runtime];
                jars.extend(same("kotlin-reflect", GROUP, "1.6.10"));
                jars.extend(exact("kotlin-daemon-embeddable"));
                jars.extend(same("trove4j", "org.jetbrains.intellij.deps", ""));
                jars.extend(same("annotations", "org.jetbrains", "13.0"));
                for name in ["kotlinx-coroutines-core-jvm", "kotlinx-coroutines-core"] {
                    jars.extend(same(name, "org.jetbrains.kotlinx", "1.8.0"));
                }
                return Some(Kotlinc::new(jars, version));
            }
        }
        Kotlinc::installed()
    }

    fn new(jars: Vec<PathBuf>, version: &str) -> Kotlinc {
        let numbers = version_of(version);
        let number = |at: usize| numbers.get(at).copied().unwrap_or(0);
        Kotlinc {
            jars,
            version: (number(0), number(1)),
        }
    }

    /// The `kotlinc` of the machine.
    fn installed() -> Option<Kotlinc> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let names: &[&str] = if cfg!(windows) {
            &["kotlinc.bat", "kotlinc.cmd", "kotlinc.exe", "kotlinc"]
        } else {
            &["kotlinc"]
        };
        let programs = std::env::split_paths(&path)
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)));
        let homes = programs.filter_map(|p| {
            let program = p.canonicalize().ok()?;
            Some(program.parent()?.parent()?.to_owned())
        });
        let home = std::env::var_os("KOTLIN_HOME").map(PathBuf::from);
        for home in home.into_iter().chain(homes) {
            for home in [home.clone(), home.join("libexec")] {
                let jar = home.join("lib/kotlin-compiler.jar");
                if jar.is_file() {
                    let version = std::fs::read_to_string(home.join("build.txt"));
                    return Some(Kotlinc::new(vec![jar], &version.unwrap_or_default()));
                }
            }
        }
        None
    }

    /// The newest Java that it can write classes for.
    fn newest_java(&self) -> u32 {
        match self.version {
            (0 | 1, minor) if minor < 9 => 18,
            (1, _) => 21,
            (2, 0) => 22,
            (2, 1) => 23,
            (2, 2) => 24,
            _ => 25,
        }
    }
}

/// What the compiler says about the text, without the paths and the code around it. `None` if all of it is about
/// other code.
fn compiler_messages(output: &str, lines: std::ops::Range<usize>) -> (Vec<String>, Vec<String>) {
    let (mut own, mut other) = (Vec::new(), Vec::new());
    for text in output.lines() {
        // `path/File.kt:12:5: error: unresolved reference 'x'.`
        let Some((place, error)) = text.split_once(": error: ") else {
            if let Some(error) = text.strip_prefix("error: ") {
                other.push(error.to_owned());
            }
            continue;
        };
        let mut numbers = place.rsplit(':').skip(1);
        let line = numbers.next().and_then(|n| n.parse::<usize>().ok());
        let error = error.trim_end_matches('.').to_owned();
        if line.is_some_and(|line| lines.contains(&line)) {
            own.push(error);
        } else {
            other.push(error);
        }
    }
    // What only follows from another error.
    let follows = |error: &String| {
        ["cannot infer type", "not enough information to infer"]
            .iter()
            .any(|text| error.to_lowercase().starts_with(text))
    };
    if !own.iter().all(follows) {
        own.retain(|error| !follows(error));
    }
    own.dedup();
    own.truncate(3);
    other.truncate(1);
    (own, other)
}

fn folders_and_module(class_path: &str, class: &str) -> (Vec<String>, Option<String>) {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let folders: Vec<String> = (class_path.split(separator))
        .filter(|entry| Path::new(entry).is_dir())
        .map(str::to_owned)
        .collect();
    let file = format!("{}.class", class.replace('.', "/"));
    let module = folders
        .iter()
        .find(|folder| Path::new(folder).join(&file).is_file())
        .and_then(|folder| {
            let files = std::fs::read_dir(Path::new(folder).join("META-INF")).ok()?;
            (files.flatten()).find_map(|f| {
                let name = f.file_name().into_string().ok()?;
                name.strip_suffix(".kotlin_module").map(str::to_owned)
            })
        });
    (folders, module)
}

/// `fun(n: Int)` in the class file: `(I)V` takes `["I"]`.
fn parameter_types(signature: &str) -> Vec<String> {
    let inner = signature
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'));
    let mut rest = inner.map_or("", |(inner, _)| inner);
    let mut types = Vec::new();
    while !rest.is_empty() {
        let dimensions = rest.len() - rest.trim_start_matches('[').len();
        let end = match rest.as_bytes().get(dimensions) {
            Some(b'L') => rest.find(';').map_or(rest.len(), |at| at + 1),
            _ => (dimensions + 1).min(rest.len()),
        };
        types.push(rest[..end].to_owned());
        rest = &rest[end..];
    }
    types
}

fn no_value(signature: &str) -> Value {
    match signature.as_bytes().first() {
        Some(b'Z') => Value::Boolean(false),
        Some(b'B') => Value::Byte(0),
        Some(b'C') => Value::Char(0),
        Some(b'S') => Value::Short(0),
        Some(b'I') => Value::Int(0),
        Some(b'J') => Value::Long(0),
        Some(b'F') => Value::Float(0.0),
        Some(b'D') => Value::Double(0.0),
        _ => Value::Object { tag: b'L', id: 0 },
    }
}

/// A variable as the source calls it: `count$iv` and, since Kotlin 2.2, `count\1` are of an inline function,
/// `$count` is one that a lambda keeps, and `$this$apply` and `$this_apply` are both the receiver of `apply`.
fn plain_name(name: &str) -> String {
    let name = name.split('\\').next().unwrap_or(name);
    let mut name = name.trim_end_matches("$delegate");
    while let Some(shorter) = name.strip_suffix("$iv") {
        name = shorter;
    }
    if name == "this_" {
        return "this$0".to_owned();
    }
    // One that a lambda in there keeps.
    let name = name
        .strip_prefix('$')
        .filter(|n| n.starts_with("$this"))
        .unwrap_or(name);
    match name.strip_prefix("$this") {
        Some(function) if !function.is_empty() => format!("this@{}", &function[1..]),
        _ => name.strip_prefix('$').unwrap_or(name).to_owned(),
    }
}

/// A variable of the program that the text uses.
struct Found {
    value: Value,
    /// Where it can be written back to.
    slot: Option<i32>,
    signature: String,
}

impl Session {
    /// A text in Kotlin code, by the interpreter if that is enough. The compiler takes seconds.
    pub(crate) fn eval_kotlin(&mut self, cx: &mut Cx, text: &str) -> anyhow::Result<Val> {
        let compiles = cx.allow_invoke && cx.fragment.is_none();
        let needed = compiles && needs_compiler(text);
        if needed {
            match self.eval_compiled_kotlin(cx, text)? {
                Ok(value) => return Ok(value),
                // Without a compiler the interpreter may still do.
                Err(missing) => {
                    let result = self.eval_text(cx, &java_from_kotlin(text));
                    return result.map_err(|_| anyhow::anyhow!(missing));
                }
            }
        }
        let calls = self.invocations;
        match self.eval_text(cx, &java_from_kotlin(text)) {
            // `a?.b` of no `a`
            Err(err) if text.contains("?.") && err.to_string().contains("NullPointer") => {
                Ok(Val::Jdwp(no_value("Ljava/lang/Object;"), None))
            }
            // Nothing has happened yet. An extension function, for example.
            Err(err) if compiles && calls == self.invocations => {
                match self.eval_compiled_kotlin(cx, text)? {
                    Ok(value) => Ok(value),
                    Err(_) => Err(err),
                }
            }
            result => result,
        }
    }

    /// The inner error says why there is no compiler.
    fn eval_compiled_kotlin(
        &mut self,
        cx: &mut Cx,
        text: &str,
    ) -> anyhow::Result<Result<Val, String>> {
        let location = cx.frame.location;
        let key: Key = (
            location.class,
            location.method,
            location.index,
            text.to_owned(),
        );
        let compiled = match self.compiled_kotlin.get(&key) {
            Some(compiled) => compiled.clone(),
            None => match self.compile_kotlin(cx, text)? {
                Ok(compiled) => {
                    let compiled = Rc::new(compiled);
                    self.compiled_kotlin.insert(key, compiled.clone());
                    compiled
                }
                Err(missing) => return Ok(Err(missing)),
            },
        };
        self.run_kotlin(cx, &compiled).map(Ok)
    }

    fn run_kotlin(&mut self, cx: &mut Cx, compiled: &CompiledKotlin) -> anyhow::Result<Val> {
        let vm = cx.vm.clone();
        let mut fields = Vec::new();
        let mut changed = Vec::new();
        for captured in &compiled.fields {
            let found = self.captured_value(cx, captured)?;
            let value = if captured.signature.starts_with(REF) && !found.signature.starts_with(REF)
            {
                // The text may change it.
                let class = (self.class_by_signature(cx, &captured.signature)?)
                    .context("The program has no kotlin.jvm.internal.Ref")?;
                let holder = self.new_object(cx, class)?;
                let (_, element) =
                    find_field(&vm, class, "element")?.context("A variable has no value")?;
                let value = self.convert_arg(
                    cx,
                    Val::Jdwp(found.value, Some(found.signature.clone())),
                    &element.signature,
                )?;
                vm.set_object_value(holder, element.id, &value)?;
                if let Some(slot) = found.slot {
                    changed.push((slot, holder, element.id, value, found.signature.clone()));
                }
                Value::Object {
                    tag: b'L',
                    id: holder,
                }
            } else {
                let value = Val::Jdwp(found.value, Some(found.signature));
                self.convert_arg(cx, value, &captured.signature)?
            };
            fields.push((captured.field, value));
        }
        let args = compiled.takes.iter().map(|ty| no_value(ty)).collect();
        let object = self.call(
            cx,
            Invoke::New {
                class: compiled.class,
                thread: cx.frame.thread,
                method: compiled.constructor,
                args,
            },
        )?;
        let object = object.object_id().context("The function was not created")?;
        for (field, value) in fields {
            vm.set_object_value(object, field, &value)?;
        }
        let result = self.call(
            cx,
            Invoke::Instance {
                object,
                class: compiled.class,
                thread: cx.frame.thread,
                method: compiled.invoke,
                args: Vec::new(),
                nonvirtual: false,
            },
        );
        for (slot, holder, element, before, signature) in changed {
            let after = vm.object_values(holder, &[element])?;
            let Some(after) = after.first().copied().filter(|after| *after != before) else {
                continue;
            };
            let after = self.convert_arg(cx, Val::Jdwp(after, None), &signature)?;
            vm.set_frame_value(cx.frame.thread, cx.frame.frame, slot, &after)?;
        }
        let result = result?;
        if let Some(id) = result.object_id().filter(|id| *id != 0) {
            let class = vm.object_type(id)?;
            if vm.class_signature(class)? == "Lkotlin/Unit;" {
                return Ok(Val::Jdwp(Value::Void, Some("V".to_owned())));
            }
        }
        let result = Val::Jdwp(result, None);
        Ok(match self.primitive(cx, &result)? {
            Some(value) => Val::Jdwp(value, None),
            None => result,
        })
    }

    fn new_object(&mut self, cx: &mut Cx, class: u64) -> anyhow::Result<u64> {
        let constructor = (cx.vm.methods(class)?.iter())
            .find(|m| m.name == "<init>" && m.signature == "()V")
            .map(|m| m.id)
            .context("The class can't be created")?;
        let object = self.call(
            cx,
            Invoke::New {
                class,
                thread: cx.frame.thread,
                method: constructor,
                args: Vec::new(),
            },
        )?;
        object.object_id().context("The object was not created")
    }

    fn captured_value(&mut self, cx: &mut Cx, captured: &Captured) -> anyhow::Result<Found> {
        let vm = cx.vm.clone();
        let frame = cx.frame;
        let this = vm.this_object(frame.thread, frame.frame)?.object_id();
        let this = this.filter(|id| *id != 0);
        let locals = self.visible_locals(&vm, &frame)?.unwrap_or_default();
        let local = |v: &Variable| -> anyhow::Result<Found> {
            let tag = v.signature.as_bytes()[0];
            let values = vm.frame_values(frame.thread, frame.frame, &[(v.slot, tag)])?;
            Ok(Found {
                value: *values.first().context("There is no value")?,
                slot: Some(v.slot),
                signature: v.signature.clone(),
            })
        };
        let object = |id: u64| Found {
            value: Value::Object { tag: b'L', id },
            slot: None,
            signature: captured.signature.clone(),
        };
        let name = plain_name(&captured.name);
        let is_a = |id: u64| -> anyhow::Result<bool> {
            let class = vm.object_type(id)?;
            is_subtype(&vm, class, &vm.class_signature(class)?, &captured.signature)
        };
        // Another variable of the same name would do harm in the wrong field.
        let fits = |found: &Found| -> anyhow::Result<bool> {
            Ok(match found.value {
                _ if captured.signature.starts_with(REF) => true,
                Value::Object { id: 0, .. } => captured.signature.starts_with(['L', '[']),
                Value::Object { id, .. } if captured.signature.starts_with(['L', '[']) => is_a(id)?,
                Value::Object { .. } => false,
                _ => !captured.signature.starts_with(['L', '[']),
            })
        };
        for v in locals.iter().rev().filter(|v| !is_marker(&v.name)) {
            if plain_name(&v.name) == name {
                let found = local(v)?;
                if fits(&found)? {
                    return Ok(found);
                }
            }
        }
        if captured.name.starts_with("this$") {
            let mut objects: Vec<u64> = this.into_iter().collect();
            objects.extend(this.into_iter().flat_map(|id| outer_instances(&vm, id)));
            for id in &objects {
                if is_a(*id)? {
                    return Ok(object(*id));
                }
            }
        }
        if captured.name.starts_with("this$") {
            // The code of an interface was a static method before Kotlin 2.2.
            for v in locals.iter().filter(|v| v.name == "$this") {
                let found = local(v)?;
                if fits(&found)? {
                    return Ok(found);
                }
            }
        }
        // What a lambda, a local class or a coroutine keeps.
        let mut holders: Vec<u64> = this.into_iter().collect();
        holders.extend(this.into_iter().flat_map(|id| outer_instances(&vm, id)));
        for id in holders {
            let class = vm.object_type(id)?;
            let field = (vm.fields(class)?.iter())
                .find(|f| f.name.starts_with('$') && !f.is_static() && plain_name(&f.name) == name)
                .cloned();
            if let Some(field) = field {
                let values = vm.object_values(id, &[field.id])?;
                let found = Found {
                    value: *values.first().context("There is no value")?,
                    slot: None,
                    signature: field.signature,
                };
                if fits(&found)? {
                    return Ok(found);
                }
            }
        }
        // The receiver of a function that was copied under another name.
        let receivers: Vec<_> = (locals.iter())
            .filter(|v| v.name.starts_with("$this$") || v.name.starts_with("$this_"))
            .collect();
        if let ([receiver], true) = (&receivers[..], name == "this@semadexCopy") {
            return local(receiver);
        }
        bail!(
            "`{}` has no value here: the code that runs does not keep it",
            if name.starts_with("this$") {
                "this"
            } else {
                &name
            }
        )
    }

    fn compile_kotlin(
        &mut self,
        cx: &mut Cx,
        text: &str,
    ) -> anyhow::Result<Result<CompiledKotlin, String>> {
        let vm = cx.vm.clone();
        let location = cx.frame.location;
        let mut class_name = vm.class_name(location.class)?;
        let line = vm
            .line_table(location.class, location.method)
            .ok()
            .and_then(|lines| lines.line_of(location.index))
            .context("The class was compiled without line numbers")?;
        let file = vm.source_file(location.class).ok().flatten();
        let mut relative = relative_source_path(&class_name, file.as_deref());
        let mut line = line;
        // In an inline function, whose code was copied to here.
        if let Some(origin) = vm
            .smap(location.class)
            .as_ref()
            .and_then(|s| s.origin(line))
        {
            line = origin.line;
            let path = smap::path_of(origin.class, origin.file_name);
            if path != relative && !origin.class.is_empty() {
                relative = path;
                class_name = origin.class.replace('/', ".");
            }
        }
        let source = match self.find_source(&relative) {
            Some(FoundSource::File(path)) => read_lossy(&path),
            Some(FoundSource::Archive { reference, .. }) => {
                self.sources.read_reference(reference).ok()
            }
            None => None,
        };
        let source = source.with_context(|| {
            format!("This needs the source of {class_name}, which was not found")
        })?;
        let tree = parse(&source).context("The source can't be read")?;
        let locals = self.visible_locals(&vm, &cx.frame)?.unwrap_or_default();
        let method = vm.method(location.class, location.method).ok().flatten();
        let method = method.map(|m| m.name).unwrap_or_default();
        let running = Running {
            in_lambda: method.contains("$lambda") || method.starts_with("invoke"),
            copied_into: (locals.iter())
                .filter_map(|v| v.name.strip_prefix("$i$a$-"))
                .filter_map(|name| name.split('-').next())
                .map(str::to_owned)
                .collect(),
            variables: locals.iter().map(|v| plain_name(&v.name)).collect(),
        };
        let row = usize::try_from(line - 1).unwrap_or(0);
        let spot = spot(&source, tree.root_node(), row, &running).with_context(|| {
            format!("No code can be evaluated at line {line} of {relative}. It may have changed since the build")
        })?;

        let class_path = self.class_path_of(cx)?;
        let separator = if cfg!(windows) { ';' } else { ':' };
        let library = (class_path.split(separator))
            .filter_map(|jar| Path::new(jar).file_stem()?.to_str())
            .find_map(|jar| {
                let version = jar.strip_prefix("kotlin-stdlib-")?;
                (version.starts_with(|c: char| c.is_ascii_digit())).then(|| version.to_owned())
            });
        let Some(compiler) = Kotlinc::find(library.as_deref().unwrap_or_default()) else {
            return Ok(Err(
                "This needs Kotlin's compiler, and Gradle and Maven have not downloaded it on this machine".to_owned(),
            ));
        };
        let version = self.property(cx, "java.specification.version")?;
        let version = version.unwrap_or_default();
        let java = version.strip_prefix("1.").unwrap_or(&version);
        let java: u32 = java.parse().unwrap_or(u32::MAX);
        let Some(program) = self.java_program(cx)? else {
            return Ok(Err(
                "This needs a Java that can run Kotlin's compiler, and none was found".to_owned(),
            ));
        };
        self.compiled_classes += 1;
        let name = format!("semadexEval{}", self.compiled_classes);
        let folder = work_folder();
        let file = relative.rsplit('/').next().unwrap_or("Main.kt");
        let (folders, module) = folders_and_module(&class_path, &class_name);
        let target = java.min(compiler.newest_java());
        let run = Run {
            compiler: &compiler,
            java: &program,
            class_path: &class_path,
            friends: &folders,
            module: module.as_deref(),
            target: if target == 8 {
                "1.8".to_owned()
            } else {
                target.to_string()
            },
            home: self.property(cx, "java.home")?,
        };
        let mut bare = false;
        let count = body_of(text).lines().count();
        let classes = loop {
            let (written, first) = with_text(&source, tree.root_node(), &spot, &name, text, bare);
            let result = run.compile(&folder, file, &written);
            let _ = std::fs::remove_dir_all(&folder);
            let output = match result? {
                Ok(classes) => break classes,
                Err(output) => output,
            };
            let (own, other) = compiler_messages(&output, first..first + count + 1);
            if !own.is_empty() {
                bail!("{}", own.join("; "));
            }
            if bare {
                bail!(
                    "The file does not compile on its own: {}",
                    other.first().map_or(output.trim(), String::as_str)
                );
            }
            bare = true;
        };
        let mut classes = classes;
        let link = format!("{name}Link");
        let uses_private = |(class, bytes): &(String, Vec<u8>)| {
            class.split('$').any(|part| part == name)
                && ClassFile::parse(bytes).is_ok_and(|class| {
                    class
                        .members()
                        .iter()
                        .any(|m| m.name.starts_with("access$"))
                })
        };
        if classes.iter().any(uses_private) {
            let package = class_name.rsplit_once('.').map_or("", |(p, _)| p);
            classes.extend(self.compile_java(
                cx,
                &folder,
                &format!("{link}.java"),
                &link_source(package, &link),
                java,
            )?);
        }
        let own = self.own_classes(cx, &class_name, &name, classes)?;
        let class = self.define(cx, location.class, own)?;
        let methods = vm.methods(class)?;
        let constructor = (methods.iter())
            .find(|m| m.name == "<init>")
            .context("The function has no constructor")?;
        let invoke = (methods.iter())
            .find(|m| m.name == "invoke")
            .context("The function has no code")?;
        let fields = (vm.fields(class)?.iter())
            .filter(|f| !f.is_static())
            .map(|f| Captured {
                field: f.id,
                name: f.name.clone(),
                signature: f.signature.clone(),
            })
            .collect();
        Ok(Ok(CompiledKotlin {
            class,
            constructor: constructor.id,
            takes: parameter_types(&constructor.signature),
            invoke: invoke.id,
            fields,
        }))
    }

    /// The `java` of the program, or else of another JDK.
    fn java_program(&mut self, cx: &mut Cx) -> anyhow::Result<Option<PathBuf>> {
        let exe = format!("java{}", std::env::consts::EXE_SUFFIX);
        let own = self.property(cx, "java.home")?.map(PathBuf::from);
        let other = || project_model::discover_jdk(None).map(|jdk| jdk.home);
        Ok((own.into_iter())
            .chain(other())
            .map(|home| home.join("bin").join(&exe))
            .find(|program| program.is_file()))
    }
}

struct Run<'a> {
    compiler: &'a Kotlinc,
    java: &'a Path,
    class_path: &'a str,
    friends: &'a [String],
    module: Option<&'a str>,
    target: String,
    home: Option<String>,
}

type Classes = Vec<(String, Vec<u8>)>;

impl Run<'_> {
    /// The classes, or what the compiler wrote.
    fn compile(
        &self,
        folder: &Path,
        file: &str,
        text: &str,
    ) -> anyhow::Result<Result<Classes, String>> {
        let _ = std::fs::remove_dir_all(folder);
        let out = folder.join("out");
        std::fs::create_dir_all(&out)?;
        let source = folder.join(file);
        std::fs::write(&source, text)?;
        // In a file, because a class path can be longer than a command may be.
        let quoted =
            |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let mut arguments = vec![
            "-no-stdlib".to_owned(),
            "-no-reflect".to_owned(),
            "-nowarn".to_owned(),
            "-Xlambdas=class".to_owned(),
            "-Xskip-metadata-version-check".to_owned(),
            "-Xskip-prerelease-check".to_owned(),
            "-Xallow-unstable-dependencies".to_owned(),
            format!("-jvm-target\n{}", self.target),
            format!("-d\n{}", quoted(&out.to_string_lossy())),
        ];
        if !self.class_path.is_empty() {
            arguments.push(format!("-classpath\n{}", quoted(self.class_path)));
        }
        if !self.friends.is_empty() {
            let friends = format!("-Xfriend-paths={}", self.friends.join(","));
            arguments.push(quoted(&friends));
        }
        if let Some(module) = self.module {
            arguments.push(format!("-module-name\n{}", quoted(module)));
        }
        if let Some(home) = &self.home {
            arguments.push(format!("-jdk-home\n{}", quoted(home)));
        }
        if text.contains("context(") {
            arguments.push(match self.compiler.version >= (2, 2) {
                true => "-Xcontext-parameters".to_owned(),
                false => "-Xcontext-receivers".to_owned(),
            });
        }
        arguments.push(quoted(&source.to_string_lossy()));
        let list = folder.join("arguments");
        std::fs::write(&list, arguments.join("\n"))?;
        let jars = std::env::join_paths(&self.compiler.jars)?;
        let output = Command::new(self.java)
            .args([
                "-Duser.language=en",
                "-Xmx1g",
                "-XX:+UseSerialGC",
                "-XX:TieredStopAtLevel=1",
                "-cp",
            ])
            .arg(jars)
            .arg("org.jetbrains.kotlin.cli.jvm.K2JVMCompiler")
            .arg(format!("@{}", list.display()))
            .env_remove("JAVA_TOOL_OPTIONS")
            .env_remove("_JAVA_OPTIONS")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("Cannot run {}", self.java.display()))?;
        if !output.status.success() {
            return Ok(Err(String::from_utf8_lossy(&output.stderr).into_owned()));
        }
        crate::compiled::classes_in(&out).map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_texts_need_no_compiler() {
        for text in [
            "item.price",
            "item?.price",
            "items[0].name == \"tea\"",
            "count > 3 && !done",
            "a!!.b",
            "x is List",
            "order.total(2)",
            "this.count + 1",
        ] {
            assert!(!needs_compiler(text), "{text}");
        }
        for text in [
            "items.map { it.name }",
            "\"$count\"",
            "a ?: b",
            "when (x) { 1 -> 2 else -> 3 }",
            "a.f().g()",
            "'a' + 1",
            "count = 3",
            "1..3",
            "x as String",
            "this@Shop",
            "if (a) 1 else 2",
            "val n = 1; n + 1",
            "a in b",
        ] {
            assert!(needs_compiler(text), "{text}");
        }
    }

    fn placed(source: &str, line: usize, running: &Running) -> String {
        let tree = parse(source).unwrap();
        let spot = spot(source, tree.root_node(), line - 1, running).unwrap();
        let (at, end) = match spot {
            Spot::Before(at) => (at, source.len()),
            Spot::Around(at, end) => (at, end),
            Spot::Copy { expression, .. } => expression,
        };
        let kind = if end == source.len() { "" } else { "= " };
        format!("{kind}{}", source[at..end].lines().next().unwrap())
    }

    #[test]
    fn the_text_goes_where_the_program_stands() {
        let source = "fun a(x: Int) = x + 1\nfun b(xs: List<Int>) {\n    val n = 1\n    if (n > 1)\n        c(n)\n    xs.forEach { x ->\n        c(x)\n    }\n    xs.map { it + n }.forEach { x -> c(x) }\n    c(\n        n,\n    )\n}\nclass C {\n    val p = a(1)\n}\n";
        let outside = Running::default();
        for (line, expected) in [
            (1, "= x + 1"),
            (3, "val n = 1"),
            (5, "= c(n)"),
            (7, "c(x)"),
            (9, "xs.map { it + n }.forEach { x -> c(x) }"),
            (11, "c("),
            (15, "= a(1)"),
        ] {
            assert_eq!(placed(source, line, &outside), expected, "line {line}");
        }
        let in_map = Running {
            copied_into: vec!["map".to_owned()],
            variables: vec!["it".to_owned()],
            ..Running::default()
        };
        assert_eq!(placed(source, 9, &in_map), "it + n }.forEach { x -> c(x) }");
        let in_each = Running {
            in_lambda: true,
            variables: vec!["x".to_owned()],
            ..Running::default()
        };
        assert_eq!(placed(source, 9, &in_each), "c(x) }");
    }

    #[test]
    fn the_source_with_the_text_in_it() {
        let source =
            "package a\nfun f(x: Int): Int = x\nfun g() {\n    h()\n}\ninline fun i() {\n    h()\n}\n";
        let tree = parse(source).unwrap();
        let spot = spot(source, tree.root_node(), 1, &Running::default()).unwrap();
        let (text, line) = with_text(source, tree.root_node(), &spot, "e1", "x\n+ 1", true);
        let expected = "@file:Suppress(\"OPT_IN_USAGE_ERROR\", \"OPT_IN_USAGE\")\npackage a\nfun f(x: Int): Int = kotlin.run { val e1 = fun(): Any? = kotlin.run<Any?> {\nx\n+ 1\n};\nx\n}\nfun g() { TODO() }\ninline fun i() {\n    h()\n}\n";
        assert_eq!((text.as_str(), line), (expected, 4));
        let source = "class A {\n    override fun A.f() = 1\n}\n";
        let tree = parse(source).unwrap();
        let spot = super::spot(source, tree.root_node(), 1, &Running::default()).unwrap();
        let (text, _) = with_text(source, tree.root_node(), &spot, "e1", "f()", false);
        let copy = "\n    override fun A.f() = 1\nfun A.semadexCopy() = kotlin.run { val e1 =";
        assert!(text.contains(copy), "{text}");
        assert_eq!(body_of("n += 1"), "n += 1\nUnit");
        assert_eq!(body_of("val a = 1; a"), "val a = 1; a");
    }

    #[test]
    fn names_of_variables_in_class_files() {
        for (name, expected) in [
            ("count", "count"),
            ("$count", "count"),
            ("item$iv$iv", "item"),
            ("item\\1", "item"),
            ("$this$apply", "this@apply"),
            ("$this_apply", "this@apply"),
            ("$this$map$iv", "this@map"),
            ("$$this$async", "this@async"),
            ("this$0", "this$0"),
            ("this_$iv", "this$0"),
        ] {
            assert_eq!(plain_name(name), expected, "{name}");
        }
        assert_eq!(
            parameter_types("(ILjava/lang/String;[[JZ)V"),
            ["I", "Ljava/lang/String;", "[[J", "Z"]
        );
    }

    #[test]
    fn lines_of_classes() {
        let text = "class A {\n  val b = object : B {\n  }\n  fun f() = g { }\n}\n";
        let mut found = class_bodies(text);
        found.sort();
        assert_eq!(found, [(1, 5), (2, 3), (4, 4)]);
    }

    #[test]
    fn messages_of_the_compiler() {
        let output = "/tmp/A.kt:3:1: error: other.\nx\n^\n/tmp/A.kt:9:1: error: cannot infer type for this parameter.\n/tmp/A.kt:9:5: error: unresolved reference 'x'.\n    x\n    ^\n";
        assert_eq!(
            compiler_messages(output, 9..10),
            (
                vec!["unresolved reference 'x'".to_owned()],
                vec!["other".to_owned()]
            )
        );
    }
}
