//! semadex: evaluates what the interpreter in `evaluator.rs` can't: lambdas, method references, anonymous classes and
//! `switch` expressions.
//!
//! The text becomes a method of a nested class that is written into a copy of the source file, so it means there what it
//! would mean in the program. The `javac` of the program's JDK compiles that copy, and only the nested class is loaded
//! into the program. `class_patch.rs` lets it use what is private.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
};

use anyhow::{bail, Context};
use syntax::{ast, NodeOrToken, SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize};

use crate::{
    class_patch::{link_source, ClassFile},
    evaluator::{Cx, Val, OBJECT},
    jdwp::{Invoke, Value, Vm},
    session::{FrameRef, Session},
    sources::{read_lossy, relative_source_path, FoundSource},
};

const ACC_PRIVATE: i32 = 2;
const OBJECT_METHODS: [&str; 6] = [
    "toString",
    "hashCode",
    "equals",
    "getClass",
    "notify",
    "notifyAll",
];
/// The parameter for the object in an interface.
const THIS: &str = "semadexThis";
const WRAP: &str = "semadexValue";

/// A loaded class whose `run` evaluates a text in one place of the program.
#[derive(Debug)]
pub(crate) struct Compiled {
    class: u64,
    constructor: u64,
    takes_this: bool,
    run: u64,
    /// The variables that `run` takes.
    names: Vec<String>,
}

/// Where a text was compiled for: class, method, position in it, text.
pub(crate) type Key = (u64, u64, u64, String);

/// Whether only the compiler can evaluate the text.
pub(crate) fn needs_compiler(text: &str) -> bool {
    use SyntaxKind::*;
    let Some(snippet) = Snippet::parse(text) else {
        return false;
    };
    snippet.body.descendants().any(|node| match node.kind() {
        LAMBDA_EXPR | METHOD_REF | SWITCH_EXPR | SWITCH_STMT | TRY_STMT | THROW_STMT
        | SYNCHRONIZED_STMT | ASSERT_STMT | LABELED_STMT | CLASS_DECL | INTERFACE_DECL
        | ENUM_DECL | RECORD_DECL | RECORD_PATTERN => true,
        // Alone it says only whether it fits.
        TYPE_PATTERN => (node.parent()).is_none_or(|n| {
            n.kind() != INSTANCEOF_EXPR
                || n.parent().is_none_or(|n| n.kind() != VARIABLE_DECLARATOR)
        }),
        // `outer.new Inner()`, or a class body
        NEW_EXPR => {
            node.first_token().is_some_and(|t| t.kind() != NEW_KW)
                || node.children().any(|n| n.kind() == CLASS_BODY)
        }
        DIM_EXPR => {
            // `new int[2][]`; with values in it the length is known.
            let siblings = node.parent().into_iter().flat_map(|n| n.children());
            node.first_child().is_none()
                && !siblings.into_iter().any(|n| n.kind() == ARRAY_INITIALIZER)
        }
        _ => false,
    })
}

/// The text as the statements of a method.
struct Snippet {
    source: String,
    /// The block of the method.
    body: SyntaxNode,
    /// The text is one expression, written here as the value of a variable.
    is_expression: bool,
}

impl Snippet {
    fn parse(text: &str) -> Option<Snippet> {
        let text = text.trim();
        let parse = |before: &str, after: &str, is_expression: bool| {
            let source = format!("class E {{ Object e() {{\n{before}{text}\n{after}}} }}");
            let parse = ast::CompilationUnit::parse(&source);
            if !parse.errors().is_empty() {
                return None;
            }
            let method = (parse.syntax_node().descendants())
                .find(|n| n.kind() == SyntaxKind::METHOD_DECL)?;
            let body = method.children().find(|n| n.kind() == SyntaxKind::BLOCK)?;
            // A `}` too many in the text ends the method early.
            let whole = usize::from(body.text_range().end()) + 2 == source.len();
            let count = body.children().count();
            (whole && count > 0 && (!is_expression || count == 1)).then_some(Snippet {
                source,
                body,
                is_expression,
            })
        };
        parse("Object v = ", ";", true)
            .or_else(|| parse("", "", false))
            .or_else(|| parse("", ";", false))
    }

    /// What it may use of the variables of the program: not what it declares itself.
    fn names(&self) -> Vec<String> {
        let mut seen: HashSet<String> = (self.body.descendants())
            .filter(|n| n.kind() == SyntaxKind::NAME)
            .map(|n| n.text().to_string().trim().to_owned())
            .collect();
        (tokens(&self.body))
            .filter(|t| t.kind() == SyntaxKind::IDENT)
            .map(|t| t.text().to_owned())
            .filter(|name| seen.insert(name.clone()))
            .collect()
    }

    /// The statements of `run`. `value`: the last expression has a value, which is the result.
    fn write(&self, this: Option<&This>, value: bool, var: bool) -> String {
        let mut edits = Vec::new();
        let own = |node: &SyntaxNode| {
            // Not in a lambda or class of the text itself.
            !(node.ancestors().skip(1))
                .take_while(|n| *n != self.body)
                .any(|n| matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
        };
        for token in tokens(&self.body).filter(|t| t.kind() == SyntaxKind::THIS_KW) {
            let in_class = (token.parent_ancestors())
                .take_while(|n| *n != self.body)
                .any(|n| n.kind() == SyntaxKind::CLASS_BODY);
            let dot = |t: Option<SyntaxToken>| t.filter(|t| t.kind() == SyntaxKind::DOT);
            if in_class || dot(token.prev_token()).is_some() {
                continue;
            }
            match (this, dot(token.next_token())) {
                (Some(this), _) => edits.push((token.text_range(), this.object.clone())),
                // An anonymous class has no name to say it with.
                (None, Some(dot)) => {
                    edits.push((token.text_range().cover(dot.text_range()), String::new()));
                }
                (None, None) => {}
            }
        }
        for node in self.body.descendants() {
            let Some(this) = this else { break };
            let in_class = (node.ancestors())
                .take_while(|n| *n != self.body)
                .any(|n| n.kind() == SyntaxKind::CLASS_BODY);
            let before = match node.kind() {
                SyntaxKind::SUPER_EXPR => format!("{}.", this.class),
                SyntaxKind::METHOD_CALL => {
                    let name = (node.first_child())
                        .filter(|n| n.kind() == SyntaxKind::NAME_REF)
                        .map(|n| n.text().to_string());
                    match name.filter(|n| this.methods.iter().any(|m| m == n.trim())) {
                        Some(_) => format!("{}.", this.object),
                        None => continue,
                    }
                }
                _ => continue,
            };
            if !in_class {
                edits.push((TextRange::empty(node.text_range().start()), before));
            }
        }
        for node in self.body.descendants() {
            if node.kind() == SyntaxKind::RETURN_STMT && own(&node) {
                if let Some(expr) = node.first_child() {
                    let range = expr.text_range();
                    edits.push((TextRange::empty(range.start()), format!("{WRAP}(")));
                    edits.push((TextRange::empty(range.end()), ")".to_owned()));
                } else {
                    let end = node.text_range().start() + TextSize::of("return");
                    edits.push((TextRange::empty(end), " null".to_owned()));
                }
            }
        }
        let last = self.body.children().last();
        let ty = if var { "var" } else { "Object" };
        if self.is_expression {
            let declaration = self.body.first_child().map(|n| n.text_range());
            let start = declaration.map_or(TextSize::from(0), |r| r.start());
            let written = TextRange::at(start, TextSize::of("Object v ="));
            if value {
                edits.push((written, format!("{ty} semadexResult =")));
            } else {
                edits.push((written, String::new()));
            }
        } else if let Some(last) = last.filter(|n| value && n.kind() == SyntaxKind::EXPR_STMT) {
            let start = last.text_range().start();
            edits.push((TextRange::empty(start), format!("{ty} semadexResult = ")));
        }
        let ends_with_value = value
            && (self.is_expression
                || (self.body.children().last())
                    .is_some_and(|n| n.kind() == SyntaxKind::EXPR_STMT));
        let inner = TextRange::new(
            self.body.text_range().start() + TextSize::from(1),
            self.body.text_range().end() - TextSize::from(1),
        );
        let statements = apply(&self.source, inner, edits);
        let result = if ends_with_value {
            format!("return {WRAP}(semadexResult);")
        } else {
            String::new()
        };
        // Behind `if (true)` the compiler accepts code that is never reached.
        format!("if (true) {{ {statements}\n{result} }} return null;")
    }

    fn has_value(&self) -> bool {
        self.is_expression
            || (self.body.children().last()).is_some_and(|n| n.kind() == SyntaxKind::EXPR_STMT)
    }
}

/// How the text gets at the object that the program runs a method of.
struct This {
    /// `Shop`
    class: String,
    /// `Shop.this`, or a parameter in an interface, whose nested classes are static.
    object: String,
    /// Methods that need it in front, because the name alone is something else in the nested class.
    methods: Vec<String>,
}

impl This {
    fn new(place: &Place, is_static: bool) -> Option<This> {
        let class = place.name.clone()?;
        let mut methods: Vec<String> = OBJECT_METHODS.map(str::to_owned).to_vec();
        // In a static method the compiler says that there is no `this`.
        if is_static || !place.is_interface() {
            return Some(This {
                object: format!("{class}.this"),
                class,
                methods,
            });
        }
        for method in place.body.children() {
            let is_static = (method.children())
                .filter(|n| n.kind() == SyntaxKind::MODIFIER_LIST)
                .any(|n| tokens(&n).any(|t| t.kind() == SyntaxKind::STATIC_KW));
            let name = method.children().find(|n| n.kind() == SyntaxKind::NAME);
            if let (SyntaxKind::METHOD_DECL, false, Some(name)) = (method.kind(), is_static, name) {
                methods.push(name.text().to_string().trim().to_owned());
            }
        }
        Some(This {
            class,
            object: THIS.to_owned(),
            methods,
        })
    }
}

fn tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> {
    node.descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
}

/// `range` of the source with the edits in it. Edits outside of it are left out.
fn apply(source: &str, range: TextRange, mut edits: Vec<(TextRange, String)>) -> String {
    edits.sort_by_key(|(range, _)| (range.start(), range.end()));
    let mut out = String::new();
    let mut at = range.start();
    for (edit, text) in edits {
        if edit.start() < at || edit.end() > range.end() {
            continue;
        }
        out.push_str(&source[TextRange::new(at, edit.start())]);
        out.push_str(&text);
        at = edit.end();
    }
    out.push_str(&source[TextRange::new(at, range.end())]);
    out
}

/// The body of the class that runs, in its source file.
struct Place {
    body: SyntaxNode,
    /// The name of the class, unless it is anonymous.
    name: Option<String>,
    /// The type parameters of the method that runs, `<T>`.
    type_params: String,
}

impl Place {
    fn is_interface(&self) -> bool {
        (self.body.parent()).is_some_and(|n| n.kind() == SyntaxKind::INTERFACE_DECL)
    }
}

/// `line` counts from 1. `class` is a binary name, `demo.Main$1`.
fn place(source: &str, root: &SyntaxNode, class: &str, line: usize) -> Option<Place> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let start = *starts.get(line.checked_sub(1)?)?;
    let end = starts.get(line).map_or(source.len(), |next| next - 1);
    let on_line = |node: &SyntaxNode| {
        let range = node.text_range();
        usize::from(range.start()) <= end && usize::from(range.end()) >= start
    };
    let class = class.rsplit('.').next()?;
    let body = root
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::CLASS_BODY && on_line(n))
        .filter(|n| is_named(n, class))
        .last()?;
    let method = body
        .children()
        .find(|n| n.kind() == SyntaxKind::METHOD_DECL && on_line(n));
    let type_params = method
        .and_then(|m| (m.children()).find(|n| n.kind() == SyntaxKind::TYPE_PARAM_LIST))
        .map(|n| n.text().to_string())
        .unwrap_or_default();
    let name = declared_name(&body);
    Some(Place {
        body,
        name,
        type_params,
    })
}

fn declared_name(body: &SyntaxNode) -> Option<String> {
    let declaration = body.parent().filter(|n| {
        use SyntaxKind::*;
        matches!(
            n.kind(),
            CLASS_DECL | INTERFACE_DECL | ENUM_DECL | RECORD_DECL | ANNOTATION_TYPE_DECL
        )
    })?;
    let name = (declaration.children()).find(|n| n.kind() == SyntaxKind::NAME)?;
    Some(name.text().to_string().trim().to_owned())
}

/// Whether the compiler gives the class with this body the name `Outer$1Local$Member`.
fn is_named(body: &SyntaxNode, name: &str) -> bool {
    let mut bodies: Vec<SyntaxNode> = (body.ancestors())
        .filter(|n| n.kind() == SyntaxKind::CLASS_BODY)
        .collect();
    bodies.reverse();
    let mut rest = name;
    for (i, body) in bodies.iter().enumerate() {
        if i > 0 {
            let Some(after) = rest.strip_prefix('$') else {
                return false;
            };
            rest = after;
            let is_member = declared_name(body).is_some()
                && (body.parent().and_then(|n| n.parent()))
                    .is_some_and(|n| n.kind() == SyntaxKind::CLASS_BODY);
            if !is_member {
                let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                if after.len() == rest.len() {
                    return false;
                }
                rest = after;
            }
        }
        if let Some(name) = declared_name(body) {
            match rest.strip_prefix(name.as_str()) {
                Some(after) => rest = after,
                None => return false,
            }
        }
    }
    rest.is_empty()
}

/// The source file with `member` at the end of the class. Other methods lose their code: it is not needed, and would
/// not compile where an annotation processor such as Lombok adds what it calls. Gives the line of `member` too.
/// `public`: private members are not. `imports`: what an expression often needs is imported.
fn with_member(
    source: &str,
    root: &SyntaxNode,
    place: &Place,
    member: &str,
    public: bool,
    imports: bool,
) -> (String, usize) {
    let mut edits: Vec<(TextRange, String)> = Vec::new();
    let mut emptied: Vec<TextRange> = Vec::new();
    for node in root.descendants() {
        let range = node.text_range();
        if emptied.iter().any(|r| r.contains_range(range)) {
            continue;
        }
        let kind = node.kind();
        if matches!(
            kind,
            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::INITIALIZER_BLOCK
        ) {
            let Some(block) = node.children().find(|n| n.kind() == SyntaxKind::BLOCK) else {
                continue;
            };
            let block_range = block.text_range();
            if block_range.contains_range(place.body.text_range()) {
                continue;
            }
            let left = match kind {
                SyntaxKind::METHOD_DECL => "throw null;".to_owned(),
                SyntaxKind::CONSTRUCTOR_DECL => (block.descendants())
                    .find(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
                    .map(|n| format!("{};", n.text().to_string().trim_end_matches(';')))
                    .unwrap_or_default(),
                _ => String::new(),
            };
            edits.push((block_range, format!("{{ {left} }}")));
            emptied.push(block_range);
        } else if kind == SyntaxKind::FIELD_DECL {
            // What only a constructor sets.
            let has_value = (node.children())
                .filter(|n| n.kind() == SyntaxKind::VARIABLE_DECLARATOR)
                .all(|n| {
                    n.children_with_tokens()
                        .any(|it| it.kind() == SyntaxKind::EQ)
                });
            let modifiers = (node.children()).find(|n| n.kind() == SyntaxKind::MODIFIER_LIST);
            let is_final = modifiers.and_then(|m| {
                m.children_with_tokens()
                    .find(|it| it.kind() == SyntaxKind::FINAL_KW)
            });
            if let Some(keyword) = is_final.filter(|_| !has_value) {
                edits.push((keyword.text_range(), String::new()));
            }
        }
    }
    if public {
        // Before Java 11 the compiler adds methods to a class that other classes read its private members with.
        let modifiers = (root.descendants()).filter(|n| n.kind() == SyntaxKind::MODIFIER_LIST);
        for token in modifiers.flat_map(|n| tokens(&n).collect::<Vec<_>>()) {
            if token.kind() == SyntaxKind::PRIVATE_KW {
                edits.push((token.text_range(), String::new()));
            }
        }
    }
    if imports {
        let after = (root.children())
            .take_while(|n| matches!(n.kind(), SyntaxKind::PACKAGE_DECL | SyntaxKind::IMPORT_DECL))
            .last()
            .map_or(TextSize::from(0), |n| n.text_range().end());
        let text = ["java.util", "java.util.function", "java.util.stream"]
            .map(|package| format!(" import {package}.*;"))
            .concat();
        edits.push((TextRange::empty(after), text));
    }
    let end = place.body.text_range().end() - TextSize::from(1);
    let is_enum = (place.body.parent()).is_some_and(|n| n.kind() == SyntaxKind::ENUM_DECL);
    let separated =
        (place.body.children_with_tokens()).any(|it| it.kind() == SyntaxKind::SEMICOLON);
    let before = if is_enum && !separated { ";" } else { "" };
    edits.push((TextRange::empty(end), format!("{before}\n{member}\n")));
    let text = apply(source, root.text_range(), edits);
    let line = text
        .find(member)
        .map_or(0, |at| text[..at].matches('\n').count())
        + 1;
    (text, line)
}

/// A type of the class file as the source writes it. `None` for a class without a name.
fn java_type(signature: &str) -> Option<String> {
    let (text, rest) = read_type(signature)?;
    rest.is_empty().then_some(text)
}

fn read_type(signature: &str) -> Option<(String, &str)> {
    let mut chars = signature.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let primitive = match first {
        'Z' => "boolean",
        'B' => "byte",
        'C' => "char",
        'S' => "short",
        'I' => "int",
        'J' => "long",
        'F' => "float",
        'D' => "double",
        '[' => {
            let (component, rest) = read_type(rest)?;
            return Some((format!("{component}[]"), rest));
        }
        'T' => {
            let (name, rest) = rest.split_once(';')?;
            return Some((name.to_owned(), rest));
        }
        'L' => return read_class(rest),
        _ => return None,
    };
    Some((primitive.to_owned(), rest))
}

fn read_class(mut rest: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    loop {
        let end = rest.find(['<', ';', '.'])?;
        let name = &rest[..end];
        // `Main$1`, `Main$1Local`
        if name
            .split('$')
            .skip(1)
            .any(|part| part.starts_with(|c: char| c.is_ascii_digit()))
        {
            return None;
        }
        out.push_str(&name.replace(['/', '$'], "."));
        rest = &rest[end..];
        if let Some(mut args) = rest.strip_prefix('<') {
            let mut written = Vec::new();
            loop {
                if let Some(after) = args.strip_prefix('>') {
                    rest = after;
                    break;
                }
                let (bound, after) = match args.split_at_checked(1)? {
                    ("*", after) => {
                        written.push("?".to_owned());
                        args = after;
                        continue;
                    }
                    ("+", after) => ("? extends ", after),
                    ("-", after) => ("? super ", after),
                    _ => ("", args),
                };
                let (argument, after) = read_type(after)?;
                written.push(format!("{bound}{argument}"));
                args = after;
            }
            out.push_str(&format!("<{}>", written.join(", ")));
        }
        if let Some(after) = rest.strip_prefix(';') {
            return Some((out, after));
        }
        rest = rest.strip_prefix('.')?;
        out.push('.');
    }
}

/// What `javac` says about the text itself, without the paths and the code around it.
fn compiler_message(output: &str, line: usize) -> String {
    let mut message = Vec::new();
    let mut fallback = None;
    let mut lines = output.lines().peekable();
    while let Some(text) = lines.next() {
        let Some((place, error)) = text.split_once(": error: ") else {
            if text.starts_with("error: ") && fallback.is_none() {
                fallback = Some(text["error: ".len()..].to_owned());
            }
            continue;
        };
        let at = place
            .rsplit(':')
            .next()
            .and_then(|n| n.parse::<usize>().ok());
        let mut details = vec![error.to_owned()];
        while let Some(next) = lines.next_if(|next| !next.contains(": error: ")) {
            let next = next.trim();
            if ["symbol:", "reason:", "("]
                .iter()
                .any(|s| next.starts_with(s))
            {
                details.push(next.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        let details = details.join(", ");
        if at.is_some_and(|at| at >= line) {
            message.push(details);
        } else if fallback.is_none() {
            fallback = Some(details);
        }
    }
    message.dedup();
    message.truncate(3);
    if message.is_empty() {
        return fallback.unwrap_or_else(|| output.trim().to_owned());
    }
    message.join("; ")
}

struct Javac {
    program: PathBuf,
    /// The version to compile for, when it is not the one of the program's own JDK.
    release: Option<u32>,
    class_path: String,
}

enum Outcome {
    Classes(Vec<(String, Vec<u8>)>),
    Failed(String),
}

impl Javac {
    fn compile(
        &self,
        folder: &Path,
        file: &str,
        text: &str,
        line: usize,
        link: (&str, &str),
    ) -> anyhow::Result<Outcome> {
        let _ = std::fs::remove_dir_all(folder);
        let out = folder.join("out");
        std::fs::create_dir_all(&out)?;
        let source = folder.join(file);
        std::fs::write(&source, text)?;
        let link_file = folder.join(link.0);
        std::fs::write(&link_file, link.1)?;
        // In a file, because a class path can be longer than a command may be.
        let quoted =
            |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let arguments = folder.join("arguments");
        std::fs::write(
            &arguments,
            format!(
                "-classpath {}\n-d {}\n{}\n{}\n",
                quoted(&self.class_path),
                quoted(&out.to_string_lossy()),
                quoted(&source.to_string_lossy()),
                quoted(&link_file.to_string_lossy())
            ),
        )?;
        let mut command = Command::new(&self.program);
        command.args([
            "-J-Duser.language=en",
            "-J-XX:+UseSerialGC",
            "-J-XX:TieredStopAtLevel=1",
        ]);
        command.args([
            "-encoding",
            "UTF-8",
            "-proc:none",
            "-implicit:none",
            "-nowarn",
            "-Xlint:none",
        ]);
        if let Some(release) = self.release {
            command.args(["--release", &release.to_string()]);
        }
        command.arg(format!("@{}", arguments.display()));
        command
            .env_remove("JAVA_TOOL_OPTIONS")
            .env_remove("JDK_JAVAC_OPTIONS");
        let output = (command.stdin(std::process::Stdio::null()).output())
            .with_context(|| format!("Cannot run {}", self.program.display()))?;
        if !output.status.success() {
            let text = String::from_utf8_lossy(&output.stderr);
            return Ok(Outcome::Failed(compiler_message(&text, line)));
        }
        Ok(Outcome::Classes(classes_in(&out)?))
    }
}

/// A folder for one text. Several programs can be debugged by one process.
pub(crate) fn work_folder() -> PathBuf {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("semadex-eval-{}-{number}", std::process::id()))
}

/// The classes that a compiler wrote to a folder: name and content, the ones with short names first.
pub(crate) fn classes_in(out: &Path) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut classes = Vec::new();
    let mut folders = vec![out.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else if let (Ok(relative), true) = (
                path.strip_prefix(out),
                path.extension().is_some_and(|e| e == "class"),
            ) {
                let name = relative
                    .with_extension("")
                    .to_string_lossy()
                    .replace('\\', "/");
                classes.push((name.replace('/', "."), std::fs::read(&path)?));
            }
        }
    }
    classes.sort_by_key(|(name, _)| (name.len(), name.clone()));
    Ok(classes)
}

/// The variables that a text uses: name, and type in the source.
struct Parameters {
    known: Vec<(String, String)>,
    /// Of a type that has no name outside of its method.
    unnamed: Vec<String>,
}

impl Session {
    pub(crate) fn eval_compiled(&mut self, cx: &mut Cx, text: &str) -> anyhow::Result<Val> {
        let location = cx.frame.location;
        let key = (
            location.class,
            location.method,
            location.index,
            text.to_owned(),
        );
        let compiled = match self.compiled.get(&key) {
            Some(compiled) => compiled.clone(),
            None => {
                let compiled = Rc::new(self.compile(cx, text)?);
                self.compiled.insert(key, compiled.clone());
                compiled
            }
        };
        let vm = cx.vm.clone();
        let mut args = Vec::new();
        for name in &compiled.names {
            let value = self.variable(cx, name)?;
            args.push(self.materialize(cx, value)?.0);
        }
        let this = vm.this_object(cx.frame.thread, cx.frame.frame)?;
        let object = self.call(
            cx,
            Invoke::New {
                class: compiled.class,
                thread: cx.frame.thread,
                method: compiled.constructor,
                args: if compiled.takes_this {
                    vec![this]
                } else {
                    Vec::new()
                },
            },
        )?;
        let result = self.call(
            cx,
            Invoke::Instance {
                object: object.object_id().context("The class was not created")?,
                class: compiled.class,
                thread: cx.frame.thread,
                method: compiled.run,
                args,
                nonvirtual: false,
            },
        )?;
        // An array with the value in it, which keeps what is primitive.
        let Some(array) = result.object_id() else {
            return Ok(Val::Jdwp(Value::Void, Some("V".to_owned())));
        };
        let signature = vm.class_signature(vm.object_type(array)?)?;
        let value = *(vm.array_values(array, 0, 1)?.first()).context("There is no result")?;
        if let Some(id) = value.object_id() {
            self.pin(&vm, id, false);
        }
        let declared = signature[1..].to_owned();
        Ok(Val::Jdwp(value, (declared != OBJECT).then_some(declared)))
    }

    /// A local variable, or one that the local or anonymous class of the frame keeps from the method around it.
    fn variable(&mut self, cx: &mut Cx, name: &str) -> anyhow::Result<Val> {
        if name == THIS {
            let this = cx.vm.this_object(cx.frame.thread, cx.frame.frame)?;
            return Ok(Val::Jdwp(this, None));
        }
        let locals = self.visible_locals(&cx.vm, &cx.frame)?.unwrap_or_default();
        if locals.iter().any(|v| v.name == name) {
            return self.eval_value_of(cx, name);
        }
        let vm = cx.vm.clone();
        let (field, object) = captured(&vm, &cx.frame, name)?
            .with_context(|| format!("The variable `{name}` is gone"))?;
        let values = vm.object_values(object, &[field.0])?;
        Ok(Val::Jdwp(
            *values.first().context("There is no value")?,
            Some(field.1),
        ))
    }

    fn parameters(&self, cx: &Cx, names: &[String]) -> anyhow::Result<Parameters> {
        let vm = &cx.vm;
        let locals = self.visible_locals(vm, &cx.frame)?.unwrap_or_default();
        let location = cx.frame.location;
        let generic = vm
            .generic_variable_signatures(location.class, location.method)
            .unwrap_or_default();
        let mut parameters = Parameters {
            known: Vec::new(),
            unnamed: Vec::new(),
        };
        for name in names {
            let signature = match locals.iter().rev().find(|v| v.name == *name) {
                Some(variable) => (generic.iter())
                    .find(|(slot, index, _)| {
                        *slot == variable.slot && *index == variable.code_index
                    })
                    .map_or(&variable.signature, |(_, _, generic)| generic)
                    .clone(),
                None => match captured(vm, &cx.frame, name)? {
                    Some(((_, signature), _)) => signature,
                    None => continue,
                },
            };
            match java_type(&signature) {
                Some(ty) => parameters.known.push((name.clone(), ty)),
                None => parameters.unnamed.push(name.clone()),
            }
        }
        Ok(parameters)
    }

    fn compile(&mut self, cx: &mut Cx, text: &str) -> anyhow::Result<Compiled> {
        let vm = cx.vm.clone();
        let class = cx.frame.location.class;
        let class_name = vm.class_name(class)?;
        let relative =
            relative_source_path(&class_name, vm.source_file(class).ok().flatten().as_deref());
        let source = match self.find_source(&relative) {
            Some(FoundSource::File(path)) => read_lossy(&path),
            Some(FoundSource::Archive { reference, .. }) => {
                self.sources.read_reference(reference).ok()
            }
            None => None,
        };
        let source = source.with_context(|| {
            format!("Lambdas, method references and `switch` need the source of {class_name}, which was not found")
        })?;
        let line = vm
            .line_table(class, cx.frame.location.method)
            .ok()
            .and_then(|lines| lines.line_of(cx.frame.location.index))
            .context("The class was compiled without line numbers")?;
        let root = ast::CompilationUnit::parse(&source).syntax_node();
        let place = place(&source, &root, &class_name, line as usize).with_context(|| {
            format!("Line {line} of {relative} is not in {class_name}: the source has changed since the build")
        })?;
        let snippet = Snippet::parse(text).context("Syntax error in the expression")?;
        let mut parameters = self.parameters(cx, &snippet.names())?;
        let is_static = vm.this_object(cx.frame.thread, cx.frame.frame)?.is_null();
        let version = self.property(cx, "java.specification.version")?;
        let version = version.unwrap_or_default();
        let java = version.strip_prefix("1.").unwrap_or(&version);
        let java: u32 = java.parse().unwrap_or(u32::MAX);
        let javac = self.javac(cx, java)?;

        self.compiled_classes += 1;
        let name = format!("SemadexEval{}", self.compiled_classes);
        let this = This::new(&place, is_static);
        if let (Some(this), true) = (&this, place.is_interface() && !is_static) {
            let is_generic = (place.body.parent().into_iter().flat_map(|n| n.children()))
                .find(|n| n.kind() == SyntaxKind::TYPE_PARAM_LIST)
                .map(|n| vec!["?"; n.children().count()].join(", "));
            let args = is_generic.map_or(String::new(), |args| format!("<{args}>"));
            let ty = format!("{}{args}", this.class);
            parameters.known.push((THIS.to_owned(), ty));
        }
        let declared: Vec<String> = (parameters.known.iter())
            .map(|(name, ty)| format!("final {ty} {name}"))
            .collect();
        let wraps: String = [
            "boolean", "byte", "char", "short", "int", "long", "float", "double", "Object",
        ]
        .iter()
        .map(|ty| format!("private Object {WRAP}({ty} v) {{ return new {ty}[] {{ v }}; }} "))
        .collect();
        let file = relative.rsplit('/').next().unwrap_or("Main.java");
        let folder = work_folder();
        let package = class_name
            .rsplit_once('.')
            .map_or("", |(package, _)| package);
        let link_name = format!("{name}Link");
        let link = link_source(package, &link_name);
        let link = (format!("{link_name}.java"), link);
        let mut value = snippet.has_value();
        // Java 8 and 9 have no `var`.
        let mut var = java >= 10;
        let mut imports = false;
        let classes = loop {
            let member = format!(
                "{}class {name} {{ {wraps}{} Object run({}) throws Throwable {{\n{} }} }}",
                if is_static { "static " } else { "" },
                place.type_params,
                declared.join(", "),
                snippet.write(this.as_ref(), value, var),
            );
            let (text, line) = with_member(&source, &root, &place, &member, java < 11, imports);
            match javac.compile(&folder, file, &text, line, (&link.0, &link.1))? {
                Outcome::Classes(classes) => break classes,
                Outcome::Failed(message) => {
                    let unknown = message.contains("cannot find symbol, symbol: ");
                    if var && message.contains("symbol: class var") {
                        var = false;
                    } else if unknown && !imports {
                        imports = true;
                    } else if value && message.contains("void") {
                        value = false;
                    } else {
                        let _ = std::fs::remove_dir_all(&folder);
                        match parameters.unnamed.iter().find(|name| message.contains(name.as_str())) {
                            Some(name) => bail!(
                                "javac: {message} (the class of `{name}` has no name outside of its method)"
                            ),
                            None => bail!("javac: {message}"),
                        }
                    }
                }
            }
        };
        let _ = std::fs::remove_dir_all(&folder);
        let own = self.own_classes(cx, &class_name, &name, classes)?;
        let class = self.define(cx, class, own)?;
        let methods = vm.methods(class)?;
        let constructor = (methods.iter())
            .find(|m| m.name == "<init>")
            .context("The class has no constructor")?;
        let run = (methods.iter())
            .find(|m| m.name == "run")
            .context("The class has no method")?;
        Ok(Compiled {
            class,
            constructor: constructor.id,
            takes_this: !constructor.signature.starts_with("()"),
            run: run.id,
            names: parameters.known.into_iter().map(|(name, _)| name).collect(),
        })
    }

    /// The compiler of the JDK that runs the program, or else of another one.
    fn javac(&mut self, cx: &mut Cx, java: u32) -> anyhow::Result<Javac> {
        let class_path = self.class_path_of(cx)?;
        let exe = format!("javac{}", std::env::consts::EXE_SUFFIX);
        if let Some(home) = self.property(cx, "java.home")?.map(PathBuf::from) {
            // The `java.home` of Java 8 is the `jre` in the JDK.
            for program in [home.join("bin").join(&exe), home.join("../bin").join(&exe)] {
                if program.is_file() {
                    return Ok(Javac {
                        program,
                        release: None,
                        class_path,
                    });
                }
            }
        }
        let program = project_model::discover_jdk(None)
            .map(|jdk| jdk.home.join("bin").join(&exe))
            .filter(|program| program.is_file())
            .context("Lambdas, method references and `switch` need a JDK with `javac`, and none was found")?;
        Ok(Javac {
            program,
            release: Some(java),
            class_path,
        })
    }

    /// Compiles one file of Java.
    pub(crate) fn compile_java(
        &mut self,
        cx: &mut Cx,
        folder: &Path,
        file: &str,
        text: &str,
        java: u32,
    ) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let javac = self.javac(cx, java)?;
        let outcome = javac.compile(folder, file, text, 1, ("Nothing.java", ""));
        let _ = std::fs::remove_dir_all(folder);
        match outcome? {
            Outcome::Classes(classes) => Ok(classes),
            Outcome::Failed(message) => bail!("javac: {message}"),
        }
    }

    pub(crate) fn class_path_of(&mut self, cx: &mut Cx) -> anyhow::Result<String> {
        let class_path = self.property(cx, "java.class.path")?.unwrap_or_default();
        let modules = self.property(cx, "jdk.module.path")?;
        Ok([Some(class_path), modules]
            .into_iter()
            .flatten()
            .filter(|path| !path.is_empty())
            .collect::<Vec<_>>()
            .join(if cfg!(windows) { ";" } else { ":" }))
    }

    pub(crate) fn property(&mut self, cx: &mut Cx, name: &str) -> anyhow::Result<Option<String>> {
        let name = self.new_string(cx, name)?;
        let value = self.call_named(
            cx,
            None,
            "Ljava/lang/System;",
            "getProperty",
            "(Ljava/lang/String;)Ljava/lang/String;",
            vec![name],
        )?;
        (value.object_id())
            .map(|id| cx.vm.string_value(id))
            .transpose()
    }

    /// Loads the classes, the first of which is the one that evaluates, next to the class `host`.
    pub(crate) fn define(
        &mut self,
        cx: &mut Cx,
        host: u64,
        classes: Vec<(String, Vec<u8>)>,
    ) -> anyhow::Result<u64> {
        let vm = cx.vm.clone();
        let loader = vm.class_loader(host)?;
        anyhow::ensure!(loader != 0, "The code of the JDK itself can't be extended");
        let mut first = None;
        let mut waiting = classes;
        // A class whose superclass is among them has to wait for that one.
        while !waiting.is_empty() {
            let mut left = Vec::new();
            let mut error = None;
            let count = waiting.len();
            for (name, bytes) in waiting {
                match self.define_class(cx, loader, &name, &bytes) {
                    Ok(class) => first = first.or(Some(class)),
                    Err(err) => {
                        error = Some(err);
                        left.push((name, bytes));
                    }
                }
            }
            if let Some(error) = error.filter(|_| left.len() == count) {
                return Err(error);
            }
            waiting = left;
        }
        let class = first.context("The compiler wrote no class")?;
        self.link_class(cx, class)?;
        vm.reflected_type(class)
    }

    fn define_class(
        &mut self,
        cx: &mut Cx,
        loader: u64,
        name: &str,
        bytes: &[u8],
    ) -> anyhow::Result<u64> {
        let array = self.byte_array(cx, bytes)?;
        let name = self.new_string(cx, name)?;
        self.call_named(
            cx,
            Some(loader),
            "Ljava/lang/ClassLoader;",
            "defineClass",
            "(Ljava/lang/String;[BII)Ljava/lang/Class;",
            vec![name, array, Value::Int(0), Value::Int(bytes.len() as i32)],
        )?
        .object_id()
        .context("The class was not loaded")
    }

    /// The classes of the text `name`, changed so that they work outside of the class they were compiled in.
    pub(crate) fn own_classes(
        &mut self,
        cx: &mut Cx,
        host: &str,
        name: &str,
        compiled: Vec<(String, Vec<u8>)>,
    ) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let vm = cx.vm.clone();
        let mut own = Vec::new();
        let mut others = HashMap::new();
        let mut link = None;
        for (class, bytes) in compiled {
            let parsed = ClassFile::parse(&bytes)?;
            let simple = class.rsplit('.').next().unwrap_or(&class);
            if simple == format!("{name}Link") {
                link = Some((class, bytes));
            } else if simple.split('$').any(|part| part == name) {
                own.push((class, parsed));
            } else {
                others.insert(class.replace('.', "/"), parsed);
            }
        }
        // What `switch` on an enum looks its numbers up in.
        let maps: HashSet<String> = (own.iter())
            .flat_map(|(_, class)| class.members())
            .filter(|m| m.name.starts_with("$SwitchMap$"))
            .map(|m| m.owner)
            .collect();
        for (i, map) in maps.into_iter().enumerate() {
            let Some(mut class) = others.remove(&map) else {
                continue;
            };
            let renamed = format!("{}$SemadexMap{i}", own[0].0.replace('.', "/"));
            class.rename(&map, &renamed);
            for (_, class) in &mut own {
                class.rename(&map, &renamed);
            }
            own.push((renamed.replace('/', "."), class));
        }
        let nest = |class: &str| class.split('$').next().unwrap_or_default().to_owned();
        let host = nest(&host.replace('.', "/"));
        let mut private = HashMap::new();
        for member in own.iter().flat_map(|(_, class)| class.members()) {
            // Kotlin writes a private function outside of a class, and a class next to it, into one file.
            let is_of_file =
                member.name.starts_with("access$") && others.contains_key(&member.owner);
            if (nest(&member.owner) != host && !is_of_file) || private.contains_key(&member) {
                continue;
            }
            if member.name.starts_with("access$") {
                let class = others.get(&member.owner);
                let behind = class.and_then(|c| c.accessed(&member.name, &member.descriptor));
                let behind = behind.with_context(|| {
                    format!(
                        "This use of a protected or `super` member of {} is not supported",
                        member.owner
                    )
                })?;
                private.insert(member, Some(behind));
                continue;
            }
            let Some(class) = self.class_by_signature(cx, &format!("L{};", member.owner))? else {
                continue;
            };
            let modifiers = if member.is_field {
                (vm.fields(class)?.iter())
                    .find(|f| f.name == member.name)
                    .map(|f| f.modifiers)
            } else {
                (vm.methods(class)?.iter())
                    .find(|m| m.name == member.name && m.signature == member.descriptor)
                    .map(|m| m.modifiers)
            };
            if modifiers.is_some_and(|m| m & ACC_PRIVATE != 0) {
                private.insert(member, None);
            }
        }
        let mut out = Vec::new();
        let mut linked = false;
        let link_name = link.as_ref().map(|(name, _)| name.replace('.', "/"));
        for (name, mut class) in own {
            linked |= class.use_private(&private, link_name.as_deref().unwrap_or_default())?;
            out.push((name, class.write()));
        }
        if linked {
            out.push(link.context("The compiler wrote no class")?);
        }
        Ok(out)
    }

    fn byte_array(&mut self, cx: &mut Cx, bytes: &[u8]) -> anyhow::Result<Value> {
        let array = self.new_array(cx, "[B", bytes.len() as i32)?;
        let values: Vec<Value> = bytes.iter().map(|b| Value::Byte(*b as i8)).collect();
        cx.vm
            .set_array_values(array.object_id().context("There is no array")?, 0, &values)?;
        Ok(array)
    }

    fn call_named(
        &mut self,
        cx: &mut Cx,
        object: Option<u64>,
        class: &str,
        name: &str,
        signature: &str,
        args: Vec<Value>,
    ) -> anyhow::Result<Value> {
        let class = self
            .class_by_signature(cx, class)?
            .with_context(|| format!("The program has no {class}"))?;
        let method = (cx.vm.methods(class)?.iter())
            .find(|m| m.name == name && m.signature == signature)
            .map(|m| m.id)
            .with_context(|| format!("The program's Java has no `{name}`"))?;
        let thread = cx.frame.thread;
        self.call(
            cx,
            match object {
                Some(object) => Invoke::Instance {
                    object,
                    class,
                    thread,
                    method,
                    args,
                    nonvirtual: false,
                },
                None => Invoke::Static {
                    class,
                    interface: false,
                    thread,
                    method,
                    args,
                },
            },
        )
    }
}

/// The field (id and type) that keeps a variable of the method around a local or anonymous class, and its object.
fn captured(vm: &Vm, frame: &FrameRef, name: &str) -> anyhow::Result<Option<((u64, String), u64)>> {
    let Some(this) = vm.this_object(frame.thread, frame.frame)?.object_id() else {
        return Ok(None);
    };
    let class = frame.location.class;
    let field = (vm.fields(class)?.iter())
        .find(|f| f.name.strip_prefix("val$") == Some(name))
        .map(|f| (f.id, f.signature.clone()));
    Ok(field.map(|field| (field, this)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_interpreter_cannot_do_needs_the_compiler() {
        for text in [
            "items.stream().filter(i -> i.price > 3).count()",
            "names.map(String::length)",
            "new Object() { }",
            "switch (n) { case 1 -> 2; default -> 3; }",
            "int n = 1; list.forEach(x -> { }); n",
            "a instanceof List l && l.isEmpty()",
            "try { f(); } finally { g(); }",
            "outer.new Inner()",
        ] {
            assert!(needs_compiler(text), "{text}");
        }
        for text in [
            "a.b(1)",
            "\"->\"",
            "new int[] {1}",
            "a -> ",
            "newest",
            "a instanceof List l",
            "f(x -> 1) }",
        ] {
            assert!(!needs_compiler(text), "{text}");
        }
    }

    #[test]
    fn types_of_class_files_as_the_source_writes_them() {
        for (signature, expected) in [
            ("[I", Some("int[]")),
            (
                "Ljava/util/Map<Ljava/lang/String;+[Ldemo/Main$Item;>;",
                Some("java.util.Map<java.lang.String, ? extends demo.Main.Item[]>"),
            ),
            ("Ldemo/Box<TT;>.Part<*>;", Some("demo.Box<T>.Part<?>")),
            ("Ldemo/Main$1Local;", None),
        ] {
            assert_eq!(java_type(signature).as_deref(), expected, "{signature}");
        }
    }

    #[test]
    fn the_class_that_runs_is_found_in_the_source() {
        let source = "package demo;\nclass A {\n  <T> void f() {\n    new Runnable() {\n      public void run() { }\n    };\n  }\n  static class B { }\n}\n";
        let root = ast::CompilationUnit::parse(source).syntax_node();
        let found =
            |class, line| place(source, &root, class, line).map(|p| (p.name, p.type_params));
        let named = |name: &str, params: &str| Some((Some(name.to_owned()), params.to_owned()));
        assert_eq!(found("demo.A", 5), named("A", "<T>"));
        assert_eq!(found("demo.A$1", 5), Some((None, String::new())));
        assert_eq!(found("demo.A$B", 8), named("B", ""));
        assert_eq!(found("demo.A$B", 5), None);
    }

    #[test]
    fn messages_of_the_compiler_without_the_code_around_the_text() {
        let output = "/tmp/A.java:3: error: other\n  x\n  ^\n/tmp/A.java:9: error: cannot find symbol\n  code\n  ^\n  symbol:   variable x\n  location: class A\n2 errors\n";
        assert_eq!(
            compiler_message(output, 9),
            "cannot find symbol, symbol: variable x"
        );
    }
}
