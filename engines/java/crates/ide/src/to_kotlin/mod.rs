//! semadex: a Java file as Kotlin. The code keeps its meaning, and the Java code that uses it still
//! compiles: static members get `@JvmStatic`, visible fields `@JvmField`. What Kotlin can't say is
//! told instead of being written wrong.

mod declarations;
mod expressions;
mod facts;
mod library;
mod statements;
#[cfg(test)]
mod tests;
mod types;

use base_db::{Db, SourceFile};
use hir::{ClassId, Ty};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxKind, SyntaxNode, SyntaxToken, TextRange,
};

use facts::{Facts, Place};

/// The text of an expression and how strongly it holds together.
#[derive(Clone, Debug)]
struct Code {
    text: String,
    level: Level,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Level {
    /// `if`, lambdas, assignments
    Lowest,
    Or,
    And,
    Equality,
    Comparison,
    /// `in`, `is`
    Named,
    Elvis,
    /// `a shl b`
    Infix,
    Range,
    Sum,
    Product,
    As,
    Prefix,
    Postfix,
}

impl Code {
    fn new(text: impl Into<String>, level: Level) -> Code {
        Code {
            text: text.into(),
            level,
        }
    }

    fn whole(text: impl Into<String>) -> Code {
        Code::new(text, Level::Postfix)
    }

    /// The text where something of at least this level has to stand.
    fn at(self, level: Level) -> String {
        if self.level < level {
            format!("({})", self.text)
        } else {
            self.text
        }
    }

    fn call(self, method: &str) -> Code {
        Code::whole(format!("{}.{method}()", self.at(Level::Postfix)))
    }

    fn not_null(self) -> Code {
        if self.text.ends_with("!!") {
            return self;
        }
        Code::whole(format!("{}!!", self.at(Level::Postfix)))
    }
}

/// Where a `return` goes.
#[derive(Clone)]
enum Target {
    /// Out of a function with this result.
    Function { result: Ty, nullable: bool },
    /// Out of a lambda, which gets a label if it needs one.
    Lambda { result: Ty, labelled: bool },
    /// There is nowhere to return to.
    Nowhere,
}

/// A loop or a `switch` that `break` and `continue` can mean.
struct Jump {
    label: Option<String>,
    /// The label is written before the loop because something needs it.
    labelled: bool,
    /// What comes before each `continue`: the update of a `for`.
    update: Vec<String>,
    is_switch: bool,
}

struct Converter<'a> {
    db: &'a dyn Db,
    file: SourceFile,
    facts: Facts<'a>,
    out: String,
    indent: usize,
    /// Comments that are written already.
    comments: FxHashSet<TextRange>,
    /// The classes around what is written now, the innermost last.
    within: Vec<hir::ClassId>,
    /// Declarations that have another name in Kotlin, or are something else there.
    renamed: FxHashMap<Place, String>,
    /// The names of each scope around the current statement.
    scopes: Vec<FxHashSet<String>>,
    /// Lines that have to come before the current statement.
    before: Vec<Vec<String>>,
    targets: Vec<Target>,
    jumps: Vec<Jump>,
    /// Methods that became properties, with the name of the property.
    accessors: FxHashMap<Place, String>,
    problem: Option<String>,
}

/// The file as Kotlin, or why that can't be done.
pub(crate) fn convert(db: &dyn Db, file: SourceFile) -> Result<String, String> {
    let parsed = base_db::parse(db, file);
    let root = parsed.syntax_node();
    if let Some(error) = parsed.errors().first() {
        return Err(format!("the file has a syntax error: {}", error.message));
    }
    let facts = Facts::new(db, file, &root);
    let mut converter = Converter {
        db,
        file,
        facts,
        out: String::new(),
        indent: 0,
        comments: FxHashSet::default(),
        within: Vec::new(),
        renamed: FxHashMap::default(),
        scopes: vec![FxHashSet::default()],
        before: Vec::new(),
        targets: Vec::new(),
        jumps: Vec::new(),
        accessors: FxHashMap::default(),
        problem: None,
    };
    converter.file(&root);
    match converter.problem {
        Some(problem) => Err(problem),
        None => Ok(with_one_suppress(&converter.out)),
    }
}

/// `@Suppress` can stand only once in front of a declaration.
fn with_one_suppress(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let names = line
            .trim_start()
            .strip_prefix("@Suppress(")
            .and_then(|it| it.strip_suffix(')'));
        let earlier = names.and_then(|_| {
            let above = lines.iter().enumerate().rev();
            above
                .take_while(|(_, it)| it.trim_start().starts_with('@'))
                .find(|(_, it)| it.trim_start().starts_with("@Suppress(") && it.ends_with(')'))
                .map(|(idx, _)| idx)
        });
        match (earlier, names) {
            (Some(earlier), Some(names)) => {
                lines[earlier].pop();
                lines[earlier].push_str(&format!(", {names})"));
            }
            _ => lines.push(line.to_owned()),
        }
    }
    lines.join("\n")
}

impl Converter<'_> {
    /// Remembers the first thing that can't be converted.
    fn fail(&mut self, node: &SyntaxNode, what: &str) -> Code {
        if self.problem.is_none() {
            let text = self.file.text(self.db);
            let start = usize::from(node.text_range().start());
            let line = text[..start].matches('\n').count() + 1;
            self.problem = Some(format!("line {line}: {what}"));
        }
        Code::whole("TODO()")
    }

    fn line(&mut self, text: &str) {
        if !text.is_empty() {
            self.out.push_str(&"    ".repeat(self.indent));
            self.out.push_str(text);
        }
        self.out.push('\n');
    }

    /// A line break in an expression, with what belongs to it further in.
    fn broken(&self) -> String {
        format!("\n{}", "    ".repeat(self.indent + 1))
    }

    /// What `write` writes, without adding it to the file.
    fn aside(&mut self, write: impl FnOnce(&mut Self)) -> String {
        let outer = std::mem::take(&mut self.out);
        write(self);
        std::mem::replace(&mut self.out, outer)
    }

    /// `{`, what `write` writes further in, and `}`.
    fn braces(&mut self, write: impl FnOnce(&mut Self)) -> String {
        self.indent += 1;
        let inner = self.aside(write);
        self.indent -= 1;
        if inner.trim().is_empty() {
            return "{}".to_owned();
        }
        format!("{{\n{inner}{}}}", "    ".repeat(self.indent))
    }

    fn comment(&mut self, token: &SyntaxToken) -> String {
        self.comments.insert(token.text_range());
        self.comment_text(token)
    }

    /// Comments nest in Kotlin, so `/*` inside of one would never end.
    fn comment_text(&self, token: &SyntaxToken) -> String {
        let text = token.text();
        if token.kind() == SyntaxKind::LINE_COMMENT {
            return text.trim_end().to_owned();
        }
        let inner = text
            .strip_prefix("/*")
            .and_then(|it| it.strip_suffix("*/"))
            .unwrap_or_default();
        let inner = inner.replace("/*", "/&#42;");
        let inner = match token.kind() {
            SyntaxKind::DOC_COMMENT => kotlin_doc(&inner),
            _ => inner,
        };
        let indent = "    ".repeat(self.indent);
        let mut lines = inner.lines();
        let mut text = format!("/*{}", lines.next().unwrap_or_default().trim_end());
        for line in lines {
            text.push('\n');
            let trimmed = line.trim();
            if trimmed.starts_with('*') {
                text.push_str(&format!("{indent} {trimmed}"));
            } else if trimmed.is_empty() && !inner.ends_with(line) {
                // An empty line of a comment stays one.
            } else if trimmed.is_empty() {
                text.push_str(&format!("{indent} "));
            } else {
                text.push_str(line.trim_end());
            }
        }
        let has_gap = inner.ends_with([' ', '\t']) && !text.ends_with(' ');
        if inner.ends_with('\n') {
            text.push_str(&format!("\n{indent} "));
        } else if has_gap {
            text.push(' ');
        }
        text + "*/"
    }

    /// The comments in `node` that nothing has written yet.
    fn left_comments(&mut self, node: &SyntaxNode) -> Vec<String> {
        let tokens: Vec<SyntaxToken> = node
            .descendants_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .filter(|it| it.kind().is_comment() && !self.comments.contains(&it.text_range()))
            .collect();
        tokens.iter().map(|it| self.comment(it)).collect()
    }

    /// How many empty lines there are before a token or node; more than one count as one.
    fn is_after_empty_line(&self, element: &syntax::SyntaxElement) -> bool {
        element.prev_sibling_or_token().is_some_and(|it| {
            it.kind() == SyntaxKind::WHITESPACE
                && it
                    .as_token()
                    .is_some_and(|it| it.text().matches('\n').count() > 1)
        })
    }

    /// A name for a new declaration in the current scope.
    fn declare(&mut self, name: &str) -> String {
        let mut free = name.to_owned();
        let mut number = 2;
        while self.scopes.last().is_some_and(|it| it.contains(&free)) {
            free = format!("{name}{number}");
            number += 1;
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(free.clone());
        }
        library::escaped(&free)
    }

    /// Declares what Java calls `name`, under another name if that one is taken.
    fn declare_name(&mut self, name: &ast::Name) -> String {
        let text = name.text();
        let own = self.declare(&text);
        if own != library::escaped(&text) {
            self.renamed.insert(name.syntax().text_range(), own.clone());
        }
        own
    }

    fn binary_name(&self, class: ClassId) -> syntax::SmolStr {
        class.binary_name(self.db)
    }

    fn is_class(&self, ty: &Ty, binary: &str) -> bool {
        ty.as_class()
            .is_some_and(|it| self.binary_name(it) == binary)
    }

    /// The package, the imports and the types.
    fn file(&mut self, root: &SyntaxNode) {
        let Some(unit) = ast::CompilationUnit::cast(root.clone()) else {
            return;
        };
        if unit.module().is_some() || hir::is_compact_source(&unit) {
            self.fail(root, "Kotlin has nothing for this kind of file");
            return;
        }
        for element in root.children_with_tokens() {
            if self.is_after_empty_line(&element) && !self.out.ends_with("\n\n") {
                self.line("");
            }
            match element {
                NodeOrToken::Token(token) if token.kind().is_comment() => {
                    let text = self.comment(&token);
                    self.line(&text);
                }
                NodeOrToken::Token(_) => {}
                NodeOrToken::Node(node) => match node.kind() {
                    SyntaxKind::PACKAGE_DECL => {
                        let name = ast::PackageDecl::cast(node.clone()).and_then(|it| it.name());
                        let name = name.map(|it| path(&it.segments())).unwrap_or_default();
                        self.line(&format!("package {name}"));
                    }
                    SyntaxKind::IMPORT_DECL => self.import(&node),
                    _ => {
                        if let Some(declaration) = ast::TypeDecl::cast(node.clone()) {
                            self.type_declaration(&declaration);
                        }
                    }
                },
            }
        }
        let mut text = self.out.trim_start_matches('\n').trim_end().to_owned();
        while text.contains("\n\n\n") {
            text = text.replace("\n\n\n", "\n\n");
        }
        self.out = text + "\n";
    }

    fn import(&mut self, node: &SyntaxNode) {
        let Some(import) = ast::ImportDecl::cast(node.clone()) else {
            return;
        };
        let Some(name) = import.name() else { return };
        if import.is_module() {
            self.fail(node, "Kotlin has no imports of modules");
            return;
        }
        let segments = name.segments();
        let text = path(&segments);
        if import.is_on_demand() {
            self.line(&format!("import {text}.*"));
            return;
        }
        if !import.is_static() {
            let meaning = name
                .name_ref()
                .and_then(|it| self.facts.meaning(&it).cloned());
            let class = match meaning {
                Some(hir::Definition::Class(class)) => Some(self.binary_name(class)),
                _ => None,
            };
            let simple = segments.last().map(|it| it.as_str()).unwrap_or_default();
            let has_type = class.is_some_and(|it| {
                library::kotlin_class(it.as_str()).is_some()
                    || matches!(
                        it.as_str(),
                        "java/lang/annotation/Target"
                            | "java/lang/annotation/Retention"
                            | "java/lang/annotation/ElementType"
                            | "java/lang/annotation/RetentionPolicy"
                    )
            });
            if has_type || hir::NullAnnotation::from_name(simple) != hir::NullAnnotation::Unknown {
                return;
            }
        }
        self.line(&format!("import {text}"));
    }
}

/// `a.in.b` with what Kotlin takes for a word quoted.
fn path(segments: &[syntax::SmolStr]) -> String {
    let escaped: Vec<String> = segments.iter().map(|it| library::escaped(it)).collect();
    escaped.join(".")
}

/// Links and code of Javadoc as KDoc has them.
fn kotlin_doc(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{@") {
        result.push_str(&rest[..start]);
        let tag = &rest[start..];
        let mut depth = 0;
        let end = tag.char_indices().find(|(_, it)| {
            match it {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let Some((end, _)) = end else {
            result.push_str(tag);
            return result;
        };
        let inside = &tag[2..end];
        let (name, value) = inside
            .split_once(char::is_whitespace)
            .unwrap_or((inside, ""));
        let is_short = !value.contains('\n') && !value.contains('`');
        match name {
            "code" | "literal" if is_short && !value.trim().is_empty() => {
                result.push_str(&format!("`{}`", value.trim()));
            }
            "link" | "linkplain" if is_short => {
                let (target, label) = value.trim().split_once(' ').unwrap_or((value.trim(), ""));
                let target = target.split('(').next().unwrap_or_default();
                let target = target.trim_start_matches('#').replace('#', ".");
                if value.contains('(') && value.contains(", ") || target.is_empty() {
                    result.push_str(&tag[..=end]);
                } else if label.is_empty() {
                    result.push_str(&format!("[{target}]"));
                } else {
                    result.push_str(&format!("[{}][{target}]", label.trim()));
                }
            }
            _ => result.push_str(&tag[..=end]),
        }
        rest = &tag[end + 1..];
    }
    result.push_str(rest);
    // `@param <T>` is `@param T`.
    let mut text = String::new();
    let mut rest = result.as_str();
    while let Some(at) = rest.find("@param <") {
        let (before, tag) = rest.split_at(at);
        text.push_str(before);
        match tag["@param <".len()..].split_once('>') {
            Some((name, after)) if !name.contains(char::is_whitespace) => {
                text.push_str(&format!("@param {name}"));
                rest = after;
            }
            _ => {
                text.push_str("@param <");
                rest = &tag["@param <".len()..];
            }
        }
    }
    text + rest
}
