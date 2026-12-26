//! semadex: files, sockets, database connections and streams of files that are
//! opened and never closed.
//!
//! Only what this code opens itself counts: `new FileInputStream(…)`,
//! `Files.lines(…)`, `DriverManager.getConnection(…)`. As soon as the value goes
//! anywhere — a field, another call, the caller, a lambda — someone else may
//! close it and nothing is said.

use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{
    mistakes::{warn, without_parens, Context},
    view::View,
    Diagnostic, DiagnosticCode,
};

/// Classes of which each object holds something of the system.
const OPENED_BY_NEW: &[&str] = &[
    "java/io/FileInputStream",
    "java/io/FileOutputStream",
    "java/io/FileReader",
    "java/io/FileWriter",
    "java/io/RandomAccessFile",
    "java/net/Socket",
    "java/net/ServerSocket",
    "java/net/DatagramSocket",
    "java/net/MulticastSocket",
    "java/util/zip/ZipFile",
    "java/util/jar/JarFile",
];

/// Classes that close what they are given: `new BufferedReader(new FileReader(f))`.
const WRAPPERS: &[&str] = &[
    "java/io/BufferedInputStream",
    "java/io/BufferedOutputStream",
    "java/io/BufferedReader",
    "java/io/BufferedWriter",
    "java/io/DataInputStream",
    "java/io/DataOutputStream",
    "java/io/InputStreamReader",
    "java/io/LineNumberReader",
    "java/io/ObjectInputStream",
    "java/io/ObjectOutputStream",
    "java/io/OutputStreamWriter",
    "java/io/PrintStream",
    "java/io/PrintWriter",
    "java/io/PushbackInputStream",
    "java/util/Scanner",
    "java/util/zip/GZIPInputStream",
    "java/util/zip/GZIPOutputStream",
    "java/util/zip/ZipInputStream",
    "java/util/zip/ZipOutputStream",
];

fn opens(owner: &str, name: &str) -> bool {
    match owner {
        "java/nio/file/Files" => matches!(
            name,
            "newInputStream"
                | "newOutputStream"
                | "newBufferedReader"
                | "newBufferedWriter"
                | "newByteChannel"
                | "newDirectoryStream"
                | "lines"
                | "list"
                | "walk"
                | "find"
        ),
        "java/sql/DriverManager" => name == "getConnection",
        "java/sql/Connection" => {
            matches!(name, "createStatement" | "prepareStatement" | "prepareCall")
        }
        "java/sql/Statement" | "java/sql/PreparedStatement" => name == "executeQuery",
        "java/nio/channels/FileChannel"
        | "java/nio/channels/SocketChannel"
        | "java/nio/channels/ServerSocketChannel" => name == "open",
        _ => false,
    }
}

/// What the expression opens, by the name to tell.
fn opened(cx: &Context<'_, '_>, expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::NewExpr(new) if new.body().is_none() => {
            let class = cx.class_of(cx.result.type_of(new.syntax().text_range())?)?;
            let simple = class.rsplit('/').next()?.to_owned();
            if OPENED_BY_NEW.contains(&class.as_str()) {
                // A `Socket()` is not connected, and a stream of a `FileDescriptor` not its own.
                let first = new.arg_list()?.args().next();
                let own = first
                    .as_ref()
                    .is_some_and(|it| !cx.is(it, "java/io/FileDescriptor"));
                return own.then_some(simple);
            }
            if WRAPPERS.contains(&class.as_str()) {
                let first = new.arg_list()?.args().next()?;
                let first = without_parens(first);
                if matches!(
                    class.as_str(),
                    "java/io/PrintWriter" | "java/io/PrintStream" | "java/util/Scanner"
                ) {
                    let of = cx.class_of(cx.type_of(&first)?)?;
                    let opens_file = of == "java/io/File"
                        || of == "java/nio/file/Path"
                        || of == "java/lang/String" && class != "java/util/Scanner";
                    if opens_file {
                        return Some(simple);
                    }
                }
                opened(cx, &first)?;
                return Some(simple);
            }
            None
        }
        ast::Expr::MethodCall(call) => {
            let (_, owner) = cx.called(call)?;
            let name = call.name_ref()?.text().to_string();
            opens(&owner, &name)
                .then(|| format!("{}.{name}()", owner.rsplit('/').next().unwrap_or_default()))
        }
        _ => None,
    }
}

/// What happens to the opened value where it is used.
enum Use {
    /// A method of it is called, or it is compared.
    Here,
    Closed,
    /// Someone else has it.
    Away,
}

fn use_of(expr: &SyntaxNode) -> Use {
    let Some(parent) = expr.parent() else {
        return Use::Away;
    };
    match parent.kind() {
        SyntaxKind::PAREN_EXPR => use_of(&parent),
        SyntaxKind::METHOD_CALL => {
            let Some(call) = ast::MethodCall::cast(parent.clone()) else {
                return Use::Away;
            };
            if call.receiver().is_none_or(|it| it.syntax() != expr) {
                return Use::Away;
            }
            let name = call
                .name_ref()
                .map(|it| it.text().to_string())
                .unwrap_or_default();
            if name == "close" || name.starts_with("close") {
                return Use::Closed;
            }
            // A call may give the thing itself back, or something that closes it.
            let is_statement = parent
                .parent()
                .is_some_and(|it| it.kind() == SyntaxKind::EXPR_STMT);
            if is_statement
                || !matches!(
                    name.as_str(),
                    "getChannel"
                        | "getInputStream"
                        | "getOutputStream"
                        | "onClose"
                        | "unwrap"
                        | "getConnection"
                        | "getStatement"
                        | "iterator"
                        | "append"
                        | "format"
                        | "printf"
                        | "stream"
                )
            {
                Use::Here
            } else {
                Use::Away
            }
        }
        SyntaxKind::BINARY_EXPR => Use::Here,
        _ => Use::Away,
    }
}

/// Values given back by a chain that still hold the opened thing:
/// `Files.lines(p).filter(…)`, `connection.prepareStatement(…)`.
fn chain_end(cx: &Context<'_, '_>, expr: &ast::Expr) -> ast::Expr {
    let mut end = expr.clone();
    while let Some(call) = end.syntax().parent().and_then(ast::MethodCall::cast) {
        if call.receiver().is_none_or(|it| it.syntax() != end.syntax()) {
            break;
        }
        let is_stream = cx
            .result
            .type_of(call.syntax().text_range())
            .is_some_and(|it| cx.extends(it, "java/util/stream/BaseStream"));
        if !is_stream {
            break;
        }
        end = ast::Expr::MethodCall(call);
    }
    end
}

fn check_opened(
    cx: &Context<'_, '_>,
    expr: &ast::Expr,
    what: &str,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let end = chain_end(cx, expr);
    let mut holder = end.syntax().clone();
    while holder
        .parent()
        .is_some_and(|it| it.kind() == SyntaxKind::PAREN_EXPR)
    {
        holder = holder.parent()?;
    }
    let parent = holder.parent()?;
    let message = match parent.kind() {
        // Used on the spot: `Files.lines(p).count()`.
        SyntaxKind::METHOD_CALL => match use_of(end.syntax()) {
            Use::Here => format!("`{what}` is never closed: open it in a `try (…)`"),
            Use::Closed | Use::Away => return None,
        },
        SyntaxKind::VARIABLE_DECLARATOR => {
            let declarator = ast::VariableDeclarator::cast(parent)?;
            let decl = declarator.syntax().parent()?;
            if decl.kind() != SyntaxKind::LOCAL_VAR_DECL {
                return None;
            }
            let name = declarator.name()?;
            let local = cx.result.local_at_decl(name.syntax().text_range())?;
            let scope = decl.parent()?;
            let text = name.text();
            for token in scope
                .descendants_with_tokens()
                .filter_map(|it| it.into_token())
            {
                if token.kind() != SyntaxKind::IDENT
                    || token.text() != text
                    || name
                        .syntax()
                        .text_range()
                        .contains_range(token.text_range())
                {
                    continue;
                }
                let node = token.parent()?;
                let used = node
                    .parent()
                    .and_then(ast::NameExpr::cast)
                    .or_else(|| ast::NameExpr::cast(node.clone()));
                let Some(used) = used else {
                    // A field, a method or a member of something else with the
                    // same name; a class in here may use the variable.
                    if token.parent_ancestors().any(|it| {
                        it.kind() == SyntaxKind::CLASS_BODY
                            && scope.text_range().contains_range(it.text_range())
                            && it != scope
                    }) {
                        return None;
                    }
                    continue;
                };
                let expr = ast::Expr::NameExpr(used.clone());
                if cx.local(&expr) != Some(local) {
                    continue;
                }
                if used
                    .syntax()
                    .ancestors()
                    .take_while(|it| *it != scope)
                    .any(|it| matches!(it.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
                {
                    return None;
                }
                if !matches!(use_of(used.syntax()), Use::Here) {
                    return None;
                }
            }
            format!("`{what}` in `{text}` is never closed: declare it in a `try (…)`")
        }
        _ => return None,
    };
    warn(
        out,
        expr.syntax().text_range(),
        DiagnosticCode::ResourceNotClosed,
        message,
    );
    Some(())
}

pub(crate) fn leaks(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for node in view.nodes() {
        let expr = match node.kind() {
            SyntaxKind::NEW_EXPR | SyntaxKind::METHOD_CALL => ast::Expr::cast(node.clone()),
            _ => None,
        };
        let Some(expr) = expr else { continue };
        // The names first: most calls open nothing.
        let may_open = match &expr {
            ast::Expr::NewExpr(it) => it.ty().is_some_and(|it| {
                let text = it.syntax().text().to_string();
                let simple = text.rsplit('.').next().unwrap_or(&text).to_owned();
                OPENED_BY_NEW
                    .iter()
                    .chain(WRAPPERS)
                    .any(|it| it.rsplit('/').next() == Some(&simple))
            }),
            ast::Expr::MethodCall(it) => it.name_ref().is_some_and(|it| {
                let name = it.text();
                [
                    "java/nio/file/Files",
                    "java/sql/DriverManager",
                    "java/sql/Connection",
                    "java/sql/Statement",
                    "java/nio/channels/FileChannel",
                ]
                .iter()
                .any(|owner| opens(owner, &name))
            }),
            _ => false,
        };
        if !may_open {
            continue;
        }
        let Some(body) = view.body_of(&node) else {
            continue;
        };
        let cx = Context {
            view,
            result: view.infer(body),
        };
        let Some(what) = opened(&cx, &expr) else {
            continue;
        };
        check_opened(&cx, &expr, &what, out);
    }
}
