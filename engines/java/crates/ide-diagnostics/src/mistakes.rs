//! semadex: calls, operators and declarations that compile but never do what
//! they say: `list.remove(i)` in a counting loop, `x << 32`, `new
//! BigDecimal(0.1)`, `s.toLowerCase().equals("Foo")`, `equals(Foo)` in place of
//! `equals(Object)`.
//!
//! Every check here is silent when the code could be right: what it says about
//! a constant is only said when the constant is known, and what it says about a
//! library call only when the call was resolved to that library.

use std::sync::Arc;

use hir::{class_header, Constant, InferenceResult, MethodId, PrimitiveType, Resolution, Ty};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{regexes, view::View, Diagnostic, DiagnosticCode, Severity};

/// What a check needs to know about the code around a node.
pub(crate) struct Context<'a, 'db> {
    pub(crate) view: &'a View<'db>,
    pub(crate) result: Arc<InferenceResult>,
}

pub(crate) fn warn(
    out: &mut Vec<Diagnostic>,
    range: TextRange,
    code: DiagnosticCode,
    message: impl Into<String>,
) {
    out.push(Diagnostic {
        range,
        message: message.into(),
        severity: Severity::Warning,
        code,
        unused: false,
    });
}

pub(crate) fn without_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::ParenExpr(paren) = &expr {
        let Some(inner) = paren.expr() else { break };
        expr = inner;
    }
    expr
}

/// The text of code without its white space, to compare two pieces of it.
pub(crate) fn squeezed(node: &SyntaxNode) -> String {
    node.descendants_with_tokens()
        .filter_map(|it| it.into_token())
        .filter(|it| !it.kind().is_trivia())
        .map(|it| it.text().to_string())
        .collect()
}

/// Whether evaluating the expression twice gives the same and does nothing:
/// names, fields, `this` and literals.
pub(crate) fn is_plain(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::NameExpr(_) | ast::Expr::ThisExpr(_) | ast::Expr::Literal(_) => true,
        ast::Expr::FieldAccess(it) => it.receiver().is_some_and(|it| is_plain(&it)),
        ast::Expr::ParenExpr(it) => it.expr().is_some_and(|it| is_plain(&it)),
        _ => false,
    }
}

/// A call that checks something in a test: what it is given is meant.
fn is_checked_by_a_test(node: &SyntaxNode) -> bool {
    node.ancestors().skip(1).any(|it| {
        ast::MethodCall::cast(it)
            .and_then(|it| it.name_ref())
            .is_some_and(|name| {
                let name = name.text();
                name.starts_with("assert")
                    || name.starts_with("expect")
                    || name.starts_with("fail")
                    || name == "catchThrowable"
                    || name == "assumeTrue"
            })
    })
}

impl Context<'_, '_> {
    pub(crate) fn type_of(&self, expr: &ast::Expr) -> Option<&Ty> {
        self.result.type_of(expr.syntax().text_range())
    }

    pub(crate) fn primitive(&self, expr: &ast::Expr) -> Option<PrimitiveType> {
        self.type_of(expr).and_then(Ty::as_primitive)
    }

    pub(crate) fn class_of(&self, ty: &Ty) -> Option<String> {
        let class = ty.as_class()?;
        Some(class_header(self.view.db, class)?.binary_name.to_string())
    }

    pub(crate) fn is(&self, expr: &ast::Expr, class: &str) -> bool {
        self.type_of(expr)
            .and_then(|it| self.class_of(it))
            .is_some_and(|it| it == class)
    }

    pub(crate) fn extends(&self, ty: &Ty, class: &str) -> bool {
        matches!(ty, Ty::Class(..) | Ty::TypeParam(_) | Ty::Intersection(_))
            && hir::lookup_class(self.view.db, self.view.platform, class).is_some_and(|class| {
                hir::find_super(self.view.db, self.view.platform, ty, class).is_some()
            })
    }

    /// The called method with the class that declares it.
    pub(crate) fn called(&self, call: &ast::MethodCall) -> Option<(MethodId, String)> {
        let name = call.name_ref()?;
        let Resolution::Method(method) = self.result.resolution(name.syntax().text_range())? else {
            return None;
        };
        let owner = class_header(self.view.db, method.class)?;
        Some((*method, owner.binary_name.to_string()))
    }

    pub(crate) fn constant(&self, expr: &ast::Expr) -> Option<Constant> {
        hir::expr_constant(self.view.db, &self.result, expr.syntax())
    }

    pub(crate) fn integer(&self, expr: &ast::Expr) -> Option<i64> {
        match self.constant(expr)? {
            Constant::Int(it) => Some(i64::from(it)),
            Constant::Long(it) => Some(it),
            Constant::Char(it) => Some(i64::from(it)),
            _ => None,
        }
    }

    pub(crate) fn string(&self, expr: &ast::Expr) -> Option<String> {
        match self.constant(expr)? {
            Constant::Str(it) => Some(it),
            _ => None,
        }
    }

    /// What the last name of a plain expression stands for.
    pub(crate) fn resolved(&self, expr: &ast::Expr) -> Option<&Resolution> {
        let name = match expr {
            ast::Expr::NameExpr(it) => it.name_ref()?,
            ast::Expr::FieldAccess(it) => it.name_ref()?,
            _ => return None,
        };
        self.result.resolution(name.syntax().text_range())
    }

    /// What a name stands for, when it is a variable of the method.
    pub(crate) fn local(&self, expr: &ast::Expr) -> Option<hir::LocalId> {
        let ast::Expr::NameExpr(name) = expr else {
            return None;
        };
        match self
            .result
            .resolution(name.name_ref()?.syntax().text_range())?
        {
            Resolution::Local(it) => Some(*it),
            _ => None,
        }
    }
}

fn arguments(call: &ast::MethodCall) -> Vec<ast::Expr> {
    call.arg_list()
        .map(|it| it.args().collect())
        .unwrap_or_default()
}

fn name_of(call: &ast::MethodCall) -> String {
    call.name_ref()
        .map(|it| it.text().to_string())
        .unwrap_or_default()
}

/// The statement right in a block that `node` is in.
fn statement_of(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors()
        .find(|it| it.parent().is_some_and(|p| p.kind() == SyntaxKind::BLOCK))
}

/// Whether the statement leaves what is around it: `break`, `return`, `throw`.
fn leaves(stmt: &SyntaxNode) -> bool {
    matches!(
        stmt.kind(),
        SyntaxKind::BREAK_STMT | SyntaxKind::RETURN_STMT | SyntaxKind::THROW_STMT
    )
}

/// Whether the loop is left after `node` ran, before its next round: one of the
/// statements after it, up to the loop, is a `break`, `return` or `throw`.
fn loop_is_left_after(node: &SyntaxNode, body: &SyntaxNode) -> bool {
    let mut at = node.clone();
    loop {
        if leaves(&at) {
            return true;
        }
        let mut next = at.next_sibling();
        while let Some(it) = next {
            if leaves(&it) {
                return true;
            }
            next = it.next_sibling();
        }
        if at == *body {
            return false;
        }
        match at.parent() {
            Some(parent) => at = parent,
            None => return false,
        }
    }
}

/// The code that runs in the method itself, without lambdas and classes in it.
pub(crate) fn runs_here(node: &SyntaxNode) -> impl Iterator<Item = SyntaxNode> {
    let mut walk = node.preorder();
    std::iter::from_fn(move || loop {
        match walk.next()? {
            syntax::WalkEvent::Enter(it) => {
                if matches!(it.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY) {
                    walk.skip_subtree();
                    continue;
                }
                return Some(it);
            }
            syntax::WalkEvent::Leave(_) => {}
        }
    })
}

/// Whether the variable called `name` gets a value in `node`.
fn is_written(node: &SyntaxNode, name: &str) -> bool {
    node.descendants()
        .any(|it| written_name(&it).as_deref() == Some(name))
}

/// The plain name that an assignment, `++` or `--` changes.
pub(crate) fn written_name(node: &SyntaxNode) -> Option<String> {
    let target = match node.kind() {
        SyntaxKind::ASSIGN_EXPR => ast::AssignExpr::cast(node.clone())?.lhs(),
        SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR => {
            changed_by_one(node)?;
            node.children().find_map(ast::Expr::cast)
        }
        _ => None,
    }?;
    let ast::Expr::NameExpr(name) = without_parens(target) else {
        return None;
    };
    Some(name.name_ref()?.text().to_string())
}

/// 1 for `x++`, -1 for `x--`.
fn changed_by_one(node: &SyntaxNode) -> Option<i64> {
    let token = match node.kind() {
        SyntaxKind::UNARY_EXPR => ast::UnaryExpr::cast(node.clone())?.op_token()?,
        SyntaxKind::POSTFIX_EXPR => ast::PostfixExpr::cast(node.clone())?.op_token()?,
        _ => return None,
    };
    match token.kind() {
        SyntaxKind::PLUS_PLUS => Some(1),
        SyntaxKind::MINUS_MINUS => Some(-1),
        _ => None,
    }
}

const IMMUTABLE_CHANGES: &[&str] = &[
    "add",
    "addAll",
    "addFirst",
    "addLast",
    "clear",
    "compute",
    "computeIfAbsent",
    "computeIfPresent",
    "merge",
    "put",
    "putAll",
    "putIfAbsent",
    "remove",
    "removeAll",
    "removeFirst",
    "removeIf",
    "removeLast",
    "replaceAll",
    "retainAll",
    "set",
    "sort",
];

/// How a collection was made that can't be changed: the call to name, and
/// whether its elements can still be replaced.
fn unchangeable(cx: &Context<'_, '_>, made: &ast::Expr) -> Option<(String, bool)> {
    let ast::Expr::MethodCall(call) = made else {
        return None;
    };
    let name = name_of(call);
    let (_, owner) = cx.called(call)?;
    let simple = owner.rsplit('/').next()?.to_owned();
    match owner.as_str() {
        "java/util/List" | "java/util/Set" | "java/util/Map"
            if matches!(&*name, "of" | "copyOf" | "ofEntries") =>
        {
            Some((format!("{simple}.{name}()"), false))
        }
        "java/util/Collections"
            if name.starts_with("unmodifiable")
                || name.starts_with("empty")
                || name.starts_with("singleton") =>
        {
            Some((format!("{simple}.{name}()"), false))
        }
        "java/util/Arrays" if name == "asList" => Some((format!("{simple}.{name}()"), true)),
        "java/util/stream/Stream" if name == "toList" => {
            Some((format!("{simple}.{name}()"), false))
        }
        _ => None,
    }
}

/// The value a variable of this method was declared with, when it never gets another.
pub(crate) fn only_value(cx: &Context<'_, '_>, expr: &ast::Expr) -> Option<ast::Expr> {
    let local = cx.result.local(cx.local(expr)?);
    if local.kind != hir::LocalKind::Local {
        return None;
    }
    let root = expr.syntax().ancestors().last()?;
    let element = root.covering_element(local.decl_range);
    let node = element.as_node().cloned().or_else(|| element.parent())?;
    let declarator = node
        .ancestors()
        .take(3)
        .find_map(ast::VariableDeclarator::cast)?;
    let decl = declarator.syntax().parent()?;
    if decl.kind() != SyntaxKind::LOCAL_VAR_DECL {
        return None;
    }
    if is_written(&decl.parent()?, &local.name) {
        return None;
    }
    declarator.initializer().map(without_parens)
}

fn check_unchangeable(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    name: &str,
    owner: &str,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    if !IMMUTABLE_CHANGES.contains(&name) || !owner.starts_with("java/util/") {
        return None;
    }
    let receiver = without_parens(call.receiver()?);
    let made = match &receiver {
        ast::Expr::MethodCall(_) => receiver.clone(),
        _ => only_value(cx, &receiver)?,
    };
    let (what, can_replace) = unchangeable(cx, &made)?;
    if can_replace && matches!(name, "set" | "sort" | "replaceAll") {
        return None;
    }
    // An empty one takes some changes that have nothing to do: `clear()`.
    if made.syntax().text().to_string().contains("empty")
        && matches!(
            name,
            "clear" | "sort" | "removeIf" | "replaceAll" | "remove" | "removeAll" | "retainAll"
        )
    {
        return None;
    }
    let expected = is_checked_by_a_test(call.syntax())
        || call
            .syntax()
            .ancestors()
            .any(|it| it.kind() == SyntaxKind::TRY_STMT || it.kind() == SyntaxKind::LAMBDA_EXPR);
    if expected {
        return None;
    }
    warn(
        out,
        call.name_ref()?.syntax().text_range(),
        DiagnosticCode::UnmodifiableModified,
        format!("`{name}()` throws: a collection made by `{what}` can't be changed"),
    );
    Some(())
}

/// Two types of which no object can be both, for elements of an array.
fn never_fits(cx: &Context<'_, '_>, from: &Ty, to: &Ty) -> bool {
    match (from, to) {
        (Ty::Primitive(a), Ty::Primitive(b)) => a != b,
        (Ty::Primitive(_), Ty::Class(..) | Ty::Array(_))
        | (Ty::Class(..) | Ty::Array(_), Ty::Primitive(_)) => true,
        (Ty::Class(a, _), Ty::Class(b, _)) => {
            let is_final = |class: hir::ClassId| {
                hir::class_data(cx.view.db, class).is_some_and(|it| it.flags.is_final())
            };
            let (db, platform) = (cx.view.db, cx.view.platform);
            (is_final(*a) || is_final(*b))
                && !hir::is_subtype(db, platform, &Ty::class(*a), &Ty::class(*b))
                && !hir::is_subtype(db, platform, &Ty::class(*b), &Ty::class(*a))
        }
        _ => false,
    }
}

fn element(ty: Option<&Ty>) -> Option<Ty> {
    match ty? {
        Ty::Array(it) => Some((**it).clone()),
        _ => None,
    }
}

fn check_format_date(cx: &Context<'_, '_>, pattern: &ast::Expr, out: &mut Vec<Diagnostic>) {
    let Some(text) = cx.string(pattern) else {
        return;
    };
    if let Some(message) = wrong_date_letter(&text) {
        warn(
            out,
            pattern.syntax().text_range(),
            DiagnosticCode::SuspiciousDateFormat,
            message,
        );
    }
}

/// What is wrong with the letters of a date pattern.
fn wrong_date_letter(pattern: &str) -> Option<String> {
    let mut quoted = false;
    let mut runs: Vec<(char, usize)> = Vec::new();
    let mut last = '\0';
    for c in pattern.chars() {
        if c == '\'' {
            quoted = !quoted;
        } else if !quoted {
            if c == last && c.is_ascii_alphabetic() {
                if let Some(run) = runs.last_mut() {
                    run.1 += 1;
                }
            } else if c.is_ascii_alphabetic() {
                runs.push((c, 1));
            }
        }
        last = if quoted { '\0' } else { c };
    }
    let has = |letter: char| runs.iter().any(|it| it.0 == letter);
    let count = |letter: char| runs.iter().filter(|it| it.0 == letter).count();
    if has('Y')
        && !has('w')
        && !has('W')
        && !has('e')
        && !has('u')
        && (has('M') || has('d') || has('L'))
    {
        return Some(
            "`Y` is the year of the week, which differs around New Year; the year is `y`"
                .to_owned(),
        );
    }
    if has('D') && has('M') {
        return Some("`D` is the day of the year; the day of the month is `d`".to_owned());
    }
    let has_hour = has('H') || has('h') || has('K') || has('k');
    if has('m') && !has_hour && !has('s') && !has('M') && has('d') && (has('y') || has('u')) {
        return Some("`m` is the minute; the month is `M`".to_owned());
    }
    if has_hour && !has('m') && count('M') > 1 {
        return Some("`M` is the month; the minute is `m`".to_owned());
    }
    None
}

/// Where a call reads a character or element right after the last one.
fn check_end(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    name: &str,
    owner: &str,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let size = match (owner, name) {
        (
            "java/lang/String"
            | "java/lang/CharSequence"
            | "java/lang/StringBuilder"
            | "java/lang/StringBuffer"
            | "java/lang/AbstractStringBuilder",
            "charAt" | "codePointAt" | "deleteCharAt" | "setCharAt",
        ) => "length",
        (_, "get" | "set") if owner.starts_with("java/util/") => "size",
        _ => return None,
    };
    if name == "deleteCharAt" && args.len() != 1 {
        return None;
    }
    let receiver = call.receiver()?;
    if !is_plain(&receiver)
        || (size == "size"
            && !cx
                .type_of(&receiver)
                .is_some_and(|it| cx.extends(it, "java/util/List")))
    {
        return None;
    }
    let index = without_parens(args.first()?.clone());
    let negative = cx.integer(&index).is_some_and(|it| it < 0);
    let at_end = matches!(&index, ast::Expr::MethodCall(it)
        if name_of(it) == size
            && arguments(it).is_empty()
            && it.receiver().is_some_and(|it| squeezed(it.syntax()) == squeezed(receiver.syntax())));
    if (negative || at_end) && !is_checked_by_a_test(call.syntax()) {
        warn(
            out,
            index.syntax().text_range(),
            DiagnosticCode::IndexOutOfBounds,
            if negative {
                "The index is always negative".to_owned()
            } else {
                format!("The index is one too high: the last one is `{size}() - 1`")
            },
        );
    }
    Some(())
}

const STRING: &str = "java/lang/String";

fn check_case(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    name: &str,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    if !matches!(
        name,
        "equals"
            | "contains"
            | "startsWith"
            | "endsWith"
            | "indexOf"
            | "lastIndexOf"
            | "contentEquals"
            | "compareTo"
    ) {
        return None;
    }
    let receiver = without_parens(call.receiver()?);
    let other = without_parens(args.first()?.clone());
    let case_of = |expr: &ast::Expr| {
        let ast::Expr::MethodCall(it) = expr else {
            return None;
        };
        let name = name_of(it);
        (matches!(&*name, "toLowerCase" | "toUpperCase")
            && cx.called(it).is_some_and(|it| it.1 == STRING))
        .then_some(name)
    };
    let (case, text, at) = if let Some(case) = case_of(&receiver) {
        (case, cx.string(&other)?, other)
    } else if name == "equals" {
        (case_of(&other)?, cx.string(&receiver)?, receiver)
    } else {
        return None;
    };
    let wrong = if case == "toLowerCase" {
        text.chars().any(|it| it.is_ascii_uppercase())
    } else {
        text.chars().any(|it| it.is_ascii_lowercase())
    };
    if wrong && !is_checked_by_a_test(call.syntax()) {
        warn(
            out,
            at.syntax().text_range(),
            DiagnosticCode::MismatchedCase,
            format!("The result of `{case}()` never matches {text:?}, which has letters of the other case"),
        );
    }
    Some(())
}

/// `remove(i)` in a loop that goes on to `i + 1`.
fn check_remove_in_loop(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let [index] = args else { return None };
    let id = cx.local(index)?;
    if cx.primitive(index) != Some(PrimitiveType::Int) {
        return None;
    }
    let name = cx.result.local(id).name.to_string();
    let around = call.syntax().ancestors().skip(1).find(|it| {
        matches!(
            it.kind(),
            SyntaxKind::FOR_STMT
                | SyntaxKind::WHILE_STMT
                | SyntaxKind::DO_WHILE_STMT
                | SyntaxKind::FOREACH_STMT
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::CLASS_BODY
        )
    })?;
    let around = ast::ForStmt::cast(around)?;
    // Only a loop over this very list: `i < list.size()`.
    let list = squeezed(call.receiver()?.syntax());
    if !squeezed(around.condition()?.syntax()).contains(&format!("{list}.size()")) {
        return None;
    }
    let updates: Vec<ast::Expr> = around.update()?.exprs().collect();
    let [update] = updates.as_slice() else {
        return None;
    };
    if changed_by_one(update.syntax()) != Some(1)
        || written_name(update.syntax()).as_deref() != Some(&*name)
    {
        return None;
    }
    let body = around.body()?;
    if is_written(body.syntax(), &name)
        || loop_is_left_after(&statement_of(call.syntax())?, body.syntax())
    {
        return None;
    }
    // `break` in another branch says nothing, a `continue` neither.
    warn(
        out,
        call.name_ref()?.syntax().text_range(),
        DiagnosticCode::RemoveInLoop,
        format!("The element after the removed one is skipped: it moves to `{name}`, and the loop goes on to the next index"),
    );
    Some(())
}

/// A change of the collection that the loop around it goes through.
fn check_change_while_iterating(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    name: &str,
    owner: &str,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    if !matches!(
        name,
        "add"
            | "addAll"
            | "remove"
            | "removeAll"
            | "removeIf"
            | "retainAll"
            | "clear"
            | "addFirst"
            | "addLast"
            | "removeFirst"
            | "removeLast"
    ) || !owner.starts_with("java/util/")
        || owner.starts_with("java/util/concurrent/")
    {
        return None;
    }
    let receiver = call.receiver()?;
    if !is_plain(&receiver) {
        return None;
    }
    let text = squeezed(receiver.syntax());
    let text = text.strip_prefix("this.").unwrap_or(&text).to_owned();
    for around in call.syntax().ancestors().skip(1) {
        if matches!(
            around.kind(),
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::METHOD_DECL
        ) {
            return None;
        }
        let Some(around) = ast::ForeachStmt::cast(around) else {
            continue;
        };
        let mut iterated = without_parens(around.iterable()?);
        if let ast::Expr::MethodCall(it) = &iterated {
            if matches!(&*name_of(it), "keySet" | "values" | "entrySet") {
                iterated = it.receiver()?;
            }
        }
        let iterated_text = squeezed(iterated.syntax());
        // `this.items` and a parameter `items` are two things.
        if iterated_text
            .strip_prefix("this.")
            .unwrap_or(&iterated_text)
            != text
            || cx.resolved(&iterated).is_none()
            || cx.resolved(&iterated) != cx.resolved(&receiver)
        {
            continue;
        }
        let body = around.body()?;
        let plain_name = text.rsplit('.').next()?;
        if is_written(body.syntax(), plain_name) || loop_is_left_after(call.syntax(), body.syntax())
        {
            return None;
        }
        let ty = cx.class_of(cx.type_of(&receiver)?)?;
        let can_be_concurrent = !matches!(
            ty.as_str(),
            "java/util/ArrayList"
                | "java/util/LinkedList"
                | "java/util/HashMap"
                | "java/util/HashSet"
                | "java/util/TreeMap"
                | "java/util/TreeSet"
                | "java/util/LinkedHashMap"
                | "java/util/LinkedHashSet"
                | "java/util/ArrayDeque"
        );
        if !ty.starts_with("java/util/")
            || ty.starts_with("java/util/concurrent/")
            || can_be_concurrent
                && ["CopyOnWrite", "Concurrent", "newKeySet"]
                    .iter()
                    .any(|it| cx.view.file_contains(it))
        {
            return None;
        }
        warn(
            out,
            call.name_ref()?.syntax().text_range(),
            DiagnosticCode::ModifiedWhileIterated,
            format!("`{text}` is changed while the loop goes through it, which throws a `ConcurrentModificationException`"),
        );
        return Some(());
    }
    None
}

fn check_logger(
    cx: &Context<'_, '_>,
    method: MethodId,
    name: &str,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    if !matches!(
        name,
        "trace" | "debug" | "info" | "warn" | "error" | "fatal"
    ) {
        return None;
    }
    let sig = hir::method_sig(cx.view.db, method);
    let at = sig
        .params
        .iter()
        .position(|it| cx.class_of(it).as_deref() == Some(STRING))?;
    let text = cx.string(args.get(at)?)?;
    let values = &args[at + 1..];
    // One array gives any number of values.
    if values
        .iter()
        .any(|it| !matches!(cx.type_of(it), Some(Ty::Class(..) | Ty::Primitive(_))))
    {
        return None;
    }
    let mut places = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if &bytes[i..i + 2] == b"{}" {
            if i == 0 || bytes[i - 1] != b'\\' {
                places += 1;
            } else {
                return None;
            }
            i += 1;
        }
        i += 1;
    }
    let throwable = values
        .last()
        .and_then(|it| cx.type_of(it))
        .is_some_and(|it| cx.extends(it, "java/lang/Throwable"));
    let given = values.len();
    let fits = given == places || throwable && given == places + 1;
    // A supplier or a plain `Object` last may be an exception.
    let unknown_last = values
        .last()
        .is_some_and(|it| cx.is(it, "java/lang/Object"));
    if fits || unknown_last || text.contains('%') && places == 0 {
        return None;
    }
    warn(
        out,
        args[at].syntax().text_range(),
        DiagnosticCode::LoggerArguments,
        format!("The message has {places} `{{}}`, but {given} values are given"),
    );
    Some(())
}

fn check_message_format(
    cx: &Context<'_, '_>,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let [pattern, values @ ..] = args else {
        return None;
    };
    let text = cx.string(pattern)?;
    if values
        .iter()
        .any(|it| !matches!(cx.type_of(it), Some(Ty::Class(..) | Ty::Primitive(_))))
    {
        return None;
    }
    let mut quoted = false;
    let mut highest = None;
    let mut rest = text.as_str();
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == '\'' {
            quoted = !quoted;
        } else if c == '{' && !quoted {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            highest = highest.max(digits.parse::<usize>().ok());
        }
    }
    let highest = highest?;
    if highest < values.len() {
        return None;
    }
    warn(
        out,
        pattern.syntax().text_range(),
        DiagnosticCode::MalformedFormatString,
        format!(
            "The message uses value `{{{highest}}}`, but only {} are given",
            values.len()
        ),
    );
    Some(())
}

/// The elements of `Set.of(…)` or keys of `Map.of(…)` that come twice.
fn check_duplicates(
    cx: &Context<'_, '_>,
    name: &str,
    owner: &str,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) {
    let step = match (owner, name) {
        ("java/util/Set", "of") => 1,
        ("java/util/Map", "of") => 2,
        _ => return,
    };
    let mut seen: Vec<String> = Vec::new();
    for arg in args.iter().step_by(step) {
        let Some(key) = key_of(cx, arg) else { continue };
        if seen.contains(&key) {
            if !is_checked_by_a_test(arg.syntax()) {
                warn(
                    out,
                    arg.syntax().text_range(),
                    DiagnosticCode::DuplicateElement,
                    format!(
                        "`{}` comes twice, which makes `{}.of()` throw",
                        arg.syntax().text(),
                        if step == 1 { "Set" } else { "Map" }
                    ),
                );
            }
        } else {
            seen.push(key);
        }
    }
}

/// What two equal keys have in common: their constant, or the constant field they name.
fn key_of(cx: &Context<'_, '_>, expr: &ast::Expr) -> Option<String> {
    if let Some(it) = cx.constant(expr) {
        return Some(format!("{it:?}"));
    }
    let name = match expr {
        ast::Expr::NameExpr(it) => it.name_ref()?,
        ast::Expr::FieldAccess(it) => it.name_ref()?,
        _ => return None,
    };
    let Resolution::Field(field) = cx.result.resolution(name.syntax().text_range())? else {
        return None;
    };
    let flags = hir::field_flags(cx.view.db, *field)?;
    (flags.is_static() && flags.is_final()).then(|| format!("{field:?}"))
}

/// Statements in a row that set the same key of a map or index of an array.
fn check_overwritten(cx: &Context<'_, '_>, block: &ast::Block, out: &mut Vec<Diagnostic>) {
    let mut run = String::new();
    let mut seen: Vec<String> = Vec::new();
    for stmt in block.statements() {
        let Some((target, key, at, value)) = set_by(cx, &stmt) else {
            run.clear();
            seen.clear();
            continue;
        };
        if target != run {
            run.clone_from(&target);
            seen.clear();
        }
        // A value that reads the map sees what was there before.
        if squeezed(value.syntax()).contains(target.rsplit('.').next().unwrap_or(&target)) {
            seen.clear();
        }
        if seen.contains(&key) {
            warn(
                out,
                at.syntax().text_range(),
                DiagnosticCode::OverwrittenKey,
                format!(
                    "`{}` was just set: this replaces the value from before",
                    at.syntax().text()
                ),
            );
        } else {
            seen.push(key);
        }
    }
}

fn set_by(
    cx: &Context<'_, '_>,
    stmt: &ast::Stmt,
) -> Option<(String, String, ast::Expr, ast::Expr)> {
    let ast::Stmt::ExprStmt(stmt) = stmt else {
        return None;
    };
    match stmt.expr()? {
        ast::Expr::MethodCall(call) if name_of(&call) == "put" => {
            let args = arguments(&call);
            let [key, value] = args.as_slice() else {
                return None;
            };
            let receiver = call.receiver()?;
            let ty = cx.class_of(cx.type_of(&receiver)?)?;
            if !is_plain(&receiver) || !ty.starts_with("java/util/") {
                return None;
            }
            Some((
                squeezed(receiver.syntax()),
                key_of(cx, key)?,
                key.clone(),
                value.clone(),
            ))
        }
        ast::Expr::AssignExpr(assign) if assign.op_token()?.kind() == SyntaxKind::EQ => {
            let ast::Expr::ArrayAccess(access) = assign.lhs()? else {
                return None;
            };
            let array = access.array()?;
            if !is_plain(&array) {
                return None;
            }
            let index = access.index()?;
            Some((
                squeezed(array.syntax()),
                key_of(cx, &index)?,
                index,
                assign.rhs()?,
            ))
        }
        _ => None,
    }
}

fn check_call(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let name_ref = call.name_ref()?;
    let name = name_ref.text().to_string();
    let args = arguments(call);
    let receiver = call.receiver().map(without_parens);
    let at = name_ref.syntax().text_range();

    if let (Some(receiver), "hashCode", []) = (&receiver, &*name, args.as_slice()) {
        if matches!(cx.type_of(receiver), Some(Ty::Array(_))) {
            warn(
                out,
                at,
                DiagnosticCode::ArrayHashCode,
                "`hashCode()` of an array ignores what is in it; use `Arrays.hashCode()`",
            );
        }
    }
    let (method, owner) = cx.called(call)?;
    if name == "equals"
        && args.len() == 1
        && args[0].syntax().text() == "null"
        && receiver.is_some()
        && hir::method_flags(cx.view.db, method).is_some_and(|it| !it.is_static())
    {
        if !is_checked_by_a_test(call.syntax()) {
            warn(
                out,
                call.syntax().text_range(),
                DiagnosticCode::EqualsNull,
                "`equals(null)` is always false; compare with `== null`",
            );
        }
        return None;
    }
    if name == "getClass" && args.is_empty() && matches!(receiver, Some(ast::Expr::ClassLiteral(_)))
    {
        warn(
            out,
            at,
            DiagnosticCode::ClassOfClass,
            "`getClass()` of a class literal is always `Class`; leave the call out",
        );
    }
    check_unchangeable(cx, call, &name, &owner, out);
    check_end(cx, call, &name, &owner, &args, out);
    if hir::method_flags(cx.view.db, method).is_some_and(|it| it.is_static()) {
        check_through_instance(cx, receiver.as_ref(), at, &name, &owner, out);
    }
    match owner.as_str() {
        STRING => {
            check_case(cx, call, &name, &args, out);
            if matches!(&*name, "matches" | "replaceAll" | "replaceFirst" | "split") {
                check_regex(cx, &name, &args, out);
            }
        }
        "java/util/regex/Pattern" if matches!(&*name, "compile" | "matches") => {
            let plain = args.get(1).is_some_and(|it| {
                name == "compile" && !cx.integer(it).is_some_and(|it| it & 0x14 == 0)
            });
            if !plain {
                check_regex(cx, &name, &args, out);
            }
        }
        "java/util/List" | "java/util/ArrayList" | "java/util/LinkedList" | "java/util/Vector"
            if name == "remove" =>
        {
            check_remove_in_loop(cx, call, &args, out);
        }
        "java/math/BigDecimal" if name == "divide" => {
            if let [by] = args.as_slice() {
                // By a power of 2, 5 or 10 every quotient ends.
                let ends = match by {
                    ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_) => {
                        matches!(
                            squeezed(by.syntax()).rsplit('.').next(),
                            Some("ONE" | "TWO" | "TEN")
                        )
                    }
                    ast::Expr::MethodCall(it) => arguments(it)
                        .first()
                        .is_some_and(|it| cx.integer(it).is_some_and(ends_after_division)),
                    ast::Expr::NewExpr(it) => it
                        .arg_list()
                        .and_then(|it| it.args().next())
                        .is_some_and(|it| {
                            cx.integer(&it)
                                .or_else(|| cx.string(&it)?.parse().ok())
                                .is_some_and(ends_after_division)
                        }),
                    _ => false,
                };
                let caught = call
                    .syntax()
                    .ancestors()
                    .any(|it| it.kind() == SyntaxKind::TRY_STMT);
                if !ends && !caught {
                    warn(out, at, DiagnosticCode::DivisionWithoutRounding, "`divide()` without a rounding mode throws when the result has no end, such as 1 / 3");
                }
            }
        }
        "java/time/format/DateTimeFormatter" if name == "ofPattern" => {
            check_format_date(cx, args.first()?, out)
        }
        "java/time/format/DateTimeFormatterBuilder" if name == "appendPattern" => {
            check_format_date(cx, args.first()?, out)
        }
        "java/text/MessageFormat" if name == "format" => {
            check_message_format(cx, &args, out);
        }
        "org/slf4j/Logger" | "org/apache/logging/log4j/Logger" => {
            check_logger(cx, method, &name, &args, out);
        }
        "java/util/Set" | "java/util/Map" if name == "of" => {
            check_duplicates(cx, &name, &owner, &args, out)
        }
        "java/util/Arrays" | "java/util/stream/Stream" if matches!(&*name, "asList" | "of") => {
            if let [one] = args.as_slice() {
                if matches!(element(cx.type_of(one)), Some(Ty::Primitive(_))) {
                    warn(out, one.syntax().text_range(), DiagnosticCode::PrimitiveArrayAsElement, "The array of primitives becomes the only element, its values are not spread");
                }
            }
        }
        "java/lang/System" if name == "arraycopy" => {
            let [from, _, to, _, _] = args.as_slice() else {
                return None;
            };
            let (Some(a), Some(b)) = (element(cx.type_of(from)), element(cx.type_of(to))) else {
                return None;
            };
            if never_fits(cx, &a, &b) {
                warn(
                    out,
                    at,
                    DiagnosticCode::SuspiciousArrayCopy,
                    format!(
                        "`arraycopy()` from `{}[]` to `{}[]` always throws",
                        a.display(cx.view.db),
                        b.display(cx.view.db)
                    ),
                );
            }
        }
        _ => {}
    }
    if name == "toArray" && args.len() == 1 {
        let made = element(cx.type_of(&args[0]))?;
        let receiver = cx.type_of(receiver.as_ref()?)?;
        let collection = hir::lookup_class(cx.view.db, cx.view.platform, "java/util/Collection")?;
        if let Some(Ty::Class(_, of)) =
            hir::find_super(cx.view.db, cx.view.platform, receiver, collection)
        {
            if of
                .first()
                .is_some_and(|it| matches!(it, Ty::Class(..)) && never_fits(cx, it, &made))
            {
                warn(
                    out,
                    args[0].syntax().text_range(),
                    DiagnosticCode::SuspiciousArrayCopy,
                    format!(
                        "An array of `{}` can't hold elements of type `{}`",
                        made.display(cx.view.db),
                        of[0].display(cx.view.db)
                    ),
                );
            }
        }
    }
    if matches!(
        &*name,
        "add" | "addAll" | "containsAll" | "removeAll" | "retainAll"
    ) && args.len() == 1
        && owner.starts_with("java/util/")
        && name != "addAll"
    {
        let receiver = receiver.as_ref()?;
        if is_plain(receiver)
            && !matches!(receiver, ast::Expr::ThisExpr(_))
            && squeezed(receiver.syntax()) == squeezed(args[0].syntax())
            && !is_checked_by_a_test(call.syntax())
        {
            warn(
                out,
                args[0].syntax().text_range(),
                DiagnosticCode::SuspiciousCall,
                format!("`{name}()` gets the collection it is called on"),
            );
        }
    }
    check_change_while_iterating(cx, call, &name, &owner, out);
    None
}

/// Whether every number divided by this one has an end when written out.
fn ends_after_division(mut by: i64) -> bool {
    if by == 0 {
        return false;
    }
    for factor in [2, 5] {
        while by % factor == 0 {
            by /= factor;
        }
    }
    by.abs() == 1
}

fn check_regex(
    cx: &Context<'_, '_>,
    name: &str,
    args: &[ast::Expr],
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let pattern = args.first()?;
    let text = cx.string(pattern)?;
    let at = pattern.syntax().text_range();
    if is_checked_by_a_test(pattern.syntax()) {
        return None;
    }
    if let Err(message) = regexes::check(&text) {
        warn(
            out,
            at,
            DiagnosticCode::InvalidRegex,
            format!("Not a regular expression: {message}"),
        );
        return None;
    }
    let one_sign = matches!(text.as_str(), "." | "|" | "$" | "^");
    let masks = args
        .get(1)
        .and_then(|it| cx.string(it))
        .is_none_or(|it| it.chars().count() == 1);
    if one_sign && (name == "split" || name.starts_with("replace") && !masks) {
        let what = match text.as_str() {
            "." => "every character",
            "|" => "between all characters",
            "$" => "the end",
            _ => "the start",
        };
        warn(out, at, DiagnosticCode::SuspiciousRegex, format!("`{text}` is a regular expression here and matches {what}; write `\\\\{text}` for the character"));
    }
    Some(())
}

fn check_through_instance(
    cx: &Context<'_, '_>,
    receiver: Option<&ast::Expr>,
    at: TextRange,
    name: &str,
    owner: &str,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let receiver = receiver?;
    let last = match receiver {
        ast::Expr::NameExpr(it) => it.name_ref(),
        ast::Expr::FieldAccess(it) => it.name_ref(),
        ast::Expr::MethodCall(it) => it.name_ref(),
        ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_) => return None,
        _ => None,
    };
    if let Some(last) = last {
        let found = cx.result.resolution(last.syntax().text_range())?;
        if !matches!(
            found,
            Resolution::Local(_) | Resolution::Field(_) | Resolution::Method(_)
        ) {
            return None;
        }
    }
    cx.type_of(receiver)?;
    let class = owner.rsplit(['/', '$']).next()?;
    warn(out, at, DiagnosticCode::StaticThroughInstance, format!("`{name}` is static and has nothing to do with the object before it; write `{class}.{name}`"));
    Some(())
}

fn check_field(
    cx: &Context<'_, '_>,
    access: &ast::FieldAccess,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let name = access.name_ref()?;
    let Resolution::Field(field) = cx.result.resolution(name.syntax().text_range())? else {
        return None;
    };
    if !hir::field_flags(cx.view.db, *field)?.is_static() {
        return None;
    }
    let owner = class_header(cx.view.db, field.class)?
        .binary_name
        .to_string();
    check_through_instance(
        cx,
        access.receiver().map(without_parens).as_ref(),
        name.syntax().text_range(),
        &name.text(),
        &owner,
        out,
    )
}

fn check_new(cx: &Context<'_, '_>, new: &ast::NewExpr, out: &mut Vec<Diagnostic>) -> Option<()> {
    let args: Vec<ast::Expr> = new.arg_list()?.args().collect();
    let first = args.first()?;
    let class = cx.class_of(cx.result.type_of(new.syntax().text_range())?)?;
    match class.as_str() {
        "java/math/BigDecimal" => {
            // `new BigDecimal(Double.MIN_VALUE)` means just that value.
            let is_written = match first {
                ast::Expr::UnaryExpr(it) => matches!(it.operand(), Some(ast::Expr::Literal(_))),
                it => matches!(it, ast::Expr::Literal(_)),
            };
            if !is_written {
                return None;
            }
            let value = match cx.constant(first)? {
                Constant::Double(it) => it,
                Constant::Float(it) => f64::from(it),
                _ => return None,
            };
            // Exact up to twenty binary places: 0.5, 0.25, 12.0.
            if (value * 1_048_576.0).fract() != 0.0 {
                warn(out, first.syntax().text_range(), DiagnosticCode::InexactDecimal, format!("`{}` has no exact `double`, and the `BigDecimal` gets all its wrong digits; write the number as a string", first.syntax().text()));
            }
        }
        "java/lang/StringBuilder" | "java/lang/StringBuffer"
            if args.len() == 1 && cx.primitive(first) == Some(PrimitiveType::Char) =>
        {
            warn(
                out,
                first.syntax().text_range(),
                DiagnosticCode::CharAsCapacity,
                "The character is taken as the capacity, not as the text; write it as a string",
            );
        }
        "java/text/SimpleDateFormat" => check_format_date(cx, first, out),
        _ => {}
    }
    Some(())
}

/// The numbers that a primitive type holds.
fn range_of(ty: PrimitiveType) -> Option<(i64, i64)> {
    Some(match ty {
        PrimitiveType::Byte => (-128, 127),
        PrimitiveType::Short => (-32_768, 32_767),
        PrimitiveType::Char => (0, 65_535),
        PrimitiveType::Int => (i64::from(i32::MIN), i64::from(i32::MAX)),
        PrimitiveType::Long => (i64::MIN, i64::MAX),
        _ => return None,
    })
}

/// The numbers an expression can give: `size()` and `length` are never negative.
fn values_of(cx: &Context<'_, '_>, expr: &ast::Expr) -> Option<(i64, i64)> {
    let full = range_of(cx.primitive(expr)?)?;
    let counts = match expr {
        ast::Expr::MethodCall(call) => {
            let name = name_of(call);
            arguments(call).is_empty()
                && matches!(&*name, "size" | "length")
                && cx
                    .called(call)
                    .is_some_and(|(_, owner)| owner.starts_with("java/"))
        }
        ast::Expr::FieldAccess(it) => {
            matches!(
                cx.result.resolution(it.name_ref()?.syntax().text_range()),
                Some(Resolution::ArrayLength)
            )
        }
        _ => false,
    };
    Some(if counts { (0, full.1) } else { full })
}

fn check_binary(
    cx: &Context<'_, '_>,
    binary: &ast::BinaryExpr,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let op = binary.op_kind()?;
    let (lhs, rhs) = (without_parens(binary.lhs()?), without_parens(binary.rhs()?));
    let at = binary.syntax().text_range();
    let ty = cx.result.type_of(at).and_then(Ty::as_primitive);
    match op {
        SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR => {
            let bits = match ty? {
                PrimitiveType::Int => 32,
                PrimitiveType::Long => 64,
                _ => return None,
            };
            let by = cx.integer(&rhs)?;
            if !(0..bits).contains(&by) && !is_checked_by_a_test(binary.syntax()) {
                warn(
                    out,
                    rhs.syntax().text_range(),
                    DiagnosticCode::ShiftOutOfRange,
                    format!(
                        "A shift by {by} is a shift by {}: only the last {} bits count",
                        by & (bits - 1),
                        if bits == 32 { 5 } else { 6 }
                    ),
                );
            }
        }
        SyntaxKind::SLASH | SyntaxKind::PERCENT => {
            range_of(ty?)?;
            if cx.integer(&rhs) == Some(0)
                && !is_checked_by_a_test(binary.syntax())
                && !binary
                    .syntax()
                    .ancestors()
                    .any(|it| it.kind() == SyntaxKind::TRY_STMT)
            {
                warn(
                    out,
                    rhs.syntax().text_range(),
                    DiagnosticCode::DivisionByZero,
                    "Division by zero",
                );
            }
            pointless(cx, binary, op, &lhs, &rhs, out);
        }
        SyntaxKind::PLUS | SyntaxKind::MINUS | SyntaxKind::STAR => {
            let ty = ty?;
            range_of(ty)?;
            overflow(cx, binary, op, ty, &lhs, &rhs, out);
            pointless(cx, binary, op, &lhs, &rhs, out);
        }
        SyntaxKind::LT
        | SyntaxKind::GT
        | SyntaxKind::LT_EQ
        | SyntaxKind::GT_EQ
        | SyntaxKind::EQ_EQ
        | SyntaxKind::NEQ => {
            let (value, constant, op) = match (cx.integer(&lhs), cx.integer(&rhs)) {
                (None, Some(it)) => (&lhs, it, op),
                (Some(it), None) => (&rhs, it, mirrored(op)),
                _ => return None,
            };
            let (low, high) = values_of(cx, value)?;
            let always = match op {
                SyntaxKind::LT if constant > high => true,
                SyntaxKind::LT if constant <= low => false,
                SyntaxKind::LT_EQ if constant >= high => true,
                SyntaxKind::LT_EQ if constant < low => false,
                SyntaxKind::GT if constant < low => true,
                SyntaxKind::GT if constant >= high => false,
                SyntaxKind::GT_EQ if constant <= low => true,
                SyntaxKind::GT_EQ if constant > high => false,
                SyntaxKind::EQ_EQ if constant < low || constant > high => false,
                SyntaxKind::NEQ if constant < low || constant > high => true,
                _ => return None,
            };
            if !is_checked_by_a_test(binary.syntax()) {
                warn(
                    out,
                    at,
                    DiagnosticCode::ConstantCondition,
                    format!(
                        "Condition is always {always}: `{}` is never outside {low} to {high}",
                        value.syntax().text()
                    ),
                );
            }
        }
        _ => {}
    }
    Some(())
}

fn mirrored(op: SyntaxKind) -> SyntaxKind {
    match op {
        SyntaxKind::LT => SyntaxKind::GT,
        SyntaxKind::GT => SyntaxKind::LT,
        SyntaxKind::LT_EQ => SyntaxKind::GT_EQ,
        SyntaxKind::GT_EQ => SyntaxKind::LT_EQ,
        it => it,
    }
}

/// Constants of which the result does not fit into its type.
fn overflow(
    cx: &Context<'_, '_>,
    binary: &ast::BinaryExpr,
    op: SyntaxKind,
    ty: PrimitiveType,
    lhs: &ast::Expr,
    rhs: &ast::Expr,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let (a, b) = (i128::from(cx.integer(lhs)?), i128::from(cx.integer(rhs)?));
    let exact = match op {
        SyntaxKind::PLUS => a + b,
        SyntaxKind::MINUS => a - b,
        _ => a * b,
    };
    let (low, high) = range_of(ty)?;
    if exact >= i128::from(low) && exact <= i128::from(high) {
        return None;
    }
    // Hash codes and bit patterns are written in hexadecimal, and
    // `MAX_VALUE + 1` says itself what it means.
    // The same goes for the large factors of a hash function.
    let is_large = |it: i128| ty == PrimitiveType::Long && it.unsigned_abs() > 1 << 40;
    if is_large(a) && is_large(b) {
        return None;
    }
    let text = squeezed(binary.syntax());
    if text.contains("0x")
        || text.contains("0X")
        || text.contains("M")
        || is_checked_by_a_test(binary.syntax())
    {
        return None;
    }
    warn(
        out,
        binary.syntax().text_range(),
        DiagnosticCode::NumericOverflow,
        format!(
            "The result {exact} does not fit into `{}`",
            if ty == PrimitiveType::Long {
                "long"
            } else {
                "int"
            }
        ),
    );
    Some(())
}

/// `x * 1`, `x + 0`: the same as `x`.
fn pointless(
    cx: &Context<'_, '_>,
    binary: &ast::BinaryExpr,
    op: SyntaxKind,
    lhs: &ast::Expr,
    rhs: &ast::Expr,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let literal = |expr: &ast::Expr| {
        matches!(expr, ast::Expr::Literal(_))
            .then(|| cx.integer(expr))
            .flatten()
    };
    let neutral = i64::from(matches!(op, SyntaxKind::STAR | SyntaxKind::SLASH));
    let kept = if literal(rhs) == Some(neutral) && op != SyntaxKind::PERCENT {
        lhs
    } else if literal(lhs) == Some(neutral) && matches!(op, SyntaxKind::PLUS | SyntaxKind::STAR) {
        rhs
    } else {
        return None;
    };
    if cx.primitive(kept)
        != cx
            .result
            .type_of(binary.syntax().text_range())
            .and_then(Ty::as_primitive)
        || literal(kept).is_some()
    {
        return None;
    }
    // In a table or a row of terms the `1 *` keeps the lines alike.
    let in_row = binary
        .syntax()
        .ancestors()
        .skip(1)
        .find(|it| it.kind() != SyntaxKind::PAREN_EXPR)
        .is_some_and(|it| {
            matches!(
                it.kind(),
                SyntaxKind::BINARY_EXPR | SyntaxKind::ARRAY_INITIALIZER | SyntaxKind::ARRAY_ACCESS
            )
        });
    if in_row {
        return None;
    }
    out.push(Diagnostic {
        range: binary.syntax().text_range(),
        message: format!("The same as `{}`", kept.syntax().text()),
        severity: Severity::Hint,
        code: DiagnosticCode::PointlessArithmetic,
        unused: false,
    });
    Some(())
}

fn check_assign(
    cx: &Context<'_, '_>,
    assign: &ast::AssignExpr,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let op = assign.op_token()?;
    if op.kind() != SyntaxKind::EQ {
        return None;
    }
    let rhs = assign.rhs()?;
    if let ast::Expr::UnaryExpr(unary) = &rhs {
        let sign = unary.op_token()?;
        let spaced = sign
            .next_token()
            .is_some_and(|it| it.kind() == SyntaxKind::WHITESPACE);
        if op.text_range().end() == sign.text_range().start()
            && spaced
            && matches!(
                sign.kind(),
                SyntaxKind::PLUS | SyntaxKind::MINUS | SyntaxKind::BANG
            )
        {
            warn(
                out,
                op.text_range().cover(sign.text_range()),
                DiagnosticCode::SuspiciousAssignment,
                format!("`={0}` assigns; `{0}=` was probably meant", sign.text()),
            );
        }
    }
    null_for_optional(cx, &rhs, cx.type_of(&assign.lhs()?), out);
    Some(())
}

fn null_for_optional(
    cx: &Context<'_, '_>,
    value: &ast::Expr,
    ty: Option<&Ty>,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    if value.syntax().text() != "null" {
        return None;
    }
    let class = cx.class_of(ty?)?;
    if class.starts_with("java/util/Optional") {
        warn(
            out,
            value.syntax().text_range(),
            DiagnosticCode::NullForOptional,
            "`null` where an `Optional` is expected; use `Optional.empty()`",
        );
    }
    Some(())
}

fn check_return(
    cx: &Context<'_, '_>,
    stmt: &ast::ReturnStmt,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let value = stmt.expr()?;
    if value.syntax().text() != "null" {
        return None;
    }
    let method = stmt.syntax().ancestors().find(|it| {
        matches!(
            it.kind(),
            SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
        )
    })?;
    let ty = cx
        .view
        .resolve_type(&ast::MethodDecl::cast(method)?.return_type()?);
    null_for_optional(cx, &value, Some(&ty), out)
}

fn check_index(
    cx: &Context<'_, '_>,
    access: &ast::ArrayAccess,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let array = without_parens(access.array()?);
    let index = without_parens(access.index()?);
    if is_checked_by_a_test(access.syntax()) {
        return None;
    }
    let mut message = None;
    if let ast::Expr::FieldAccess(it) = &index {
        let is_length = matches!(
            cx.result.resolution(it.name_ref()?.syntax().text_range()),
            Some(Resolution::ArrayLength)
        );
        if is_length
            && is_plain(&array)
            && it
                .receiver()
                .is_some_and(|it| squeezed(it.syntax()) == squeezed(array.syntax()))
        {
            message = Some("The index is one too high: the last one is `length - 1`".to_owned());
        }
    } else if let Some(index) = cx.integer(&index) {
        if index < 0 {
            message = Some("The index is always negative".to_owned());
        } else if let Some(size) = only_value(cx, &array).and_then(|it| size_of(cx, &it)) {
            if index >= size {
                message = Some(format!("The array has only {size} elements"));
            }
        }
    }
    warn(
        out,
        index.syntax().text_range(),
        DiagnosticCode::IndexOutOfBounds,
        message?,
    );
    Some(())
}

/// How many elements a new array has.
fn size_of(cx: &Context<'_, '_>, made: &ast::Expr) -> Option<i64> {
    match made {
        ast::Expr::ArrayCreationExpr(it) => match it.initializer() {
            Some(values) => i64::try_from(values.exprs().count()).ok(),
            None => cx.integer(&it.dims().next()?.expr()?),
        },
        ast::Expr::ArrayInitializer(it) => i64::try_from(it.exprs().count()).ok(),
        _ => None,
    }
}

fn check_cast(cx: &Context<'_, '_>, cast: &ast::CastExpr, out: &mut Vec<Diagnostic>) -> Option<()> {
    let ast::Expr::MethodCall(call) = cast.expr()? else {
        return None;
    };
    if name_of(&call) != "random"
        || !matches!(
            cast.ty()?.syntax().text().to_string().as_str(),
            "int" | "long"
        )
    {
        return None;
    }
    if cx.called(&call)?.1 == "java/lang/Math" {
        warn(out, cast.syntax().text_range(), DiagnosticCode::RandomCast, "`Math.random()` is below 1, so the cast always gives 0; multiply first, in parentheses");
    }
    Some(())
}

/// Whether the name is read anywhere in the code.
fn mentions(node: &SyntaxNode, name: &str) -> bool {
    node.descendants_with_tokens()
        .filter_map(|it| it.into_token())
        .any(|it| it.kind() == SyntaxKind::IDENT && it.text() == name)
}

/// A comparison of two values that looks at only one, or never says "less".
fn check_comparator(
    body: &SyntaxNode,
    names: [String; 2],
    values: &[ast::Expr],
    at: TextRange,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let mut results = Vec::new();
    for value in values {
        branches(value.clone(), &mut results);
    }
    let texts: Vec<String> = results.iter().map(|it| squeezed(it.syntax())).collect();
    if texts.is_empty() || texts.iter().all(|it| it == "0") {
        return None;
    }
    let unread = names.iter().find(|it| !mentions(body, it));
    if let Some(unread) = unread {
        // An answer without either of them is written on purpose, as in a stub.
        if names.iter().any(|it| mentions(body, it)) {
            warn(
                out,
                at,
                DiagnosticCode::SuspiciousComparator,
                format!("The comparison never looks at `{unread}`"),
            );
        }
        return Some(());
    }
    if texts.len() > 1 && texts.iter().all(|it| it == "0" || it == "1") {
        warn(out, at, DiagnosticCode::SuspiciousComparator, "The comparison never says that the first one is less, so the order depends on the sort");
    }
    Some(())
}

/// The values that a `? :` can give.
fn branches(expr: ast::Expr, out: &mut Vec<ast::Expr>) {
    match without_parens(expr) {
        ast::Expr::ConditionalExpr(it) => {
            for branch in [it.then_expr(), it.else_expr()].into_iter().flatten() {
                branches(branch, out);
            }
        }
        it => out.push(it),
    }
}

fn returned(block: &ast::Block) -> Vec<ast::Expr> {
    runs_here(block.syntax())
        .filter_map(ast::ReturnStmt::cast)
        .filter_map(|it| it.expr())
        .collect()
}

fn check_lambda(
    cx: &Context<'_, '_>,
    lambda: &ast::LambdaExpr,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let params: Vec<String> = lambda
        .param_list()?
        .params()
        .filter_map(|it| it.name())
        .map(|it| it.text().to_string())
        .collect();
    let [a, b] = params.try_into().ok()?;
    let ty = cx.result.type_of(lambda.syntax().text_range())?;
    if cx.class_of(ty)? != "java/util/Comparator" || a == "_" || b == "_" {
        return None;
    }
    let (body, values) = match (lambda.body_expr(), lambda.body_block()) {
        (Some(it), _) => (it.syntax().clone(), vec![it]),
        (_, Some(it)) => (it.syntax().clone(), returned(&it)),
        _ => return None,
    };
    check_comparator(
        &body,
        [a, b],
        &values,
        lambda.param_list()?.syntax().text_range(),
        out,
    )
}

fn check_method(
    view: &View<'_>,
    method: &ast::MethodDecl,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let name_node = method.name()?;
    let name = name_node.text().to_string();
    let at = name_node.syntax().text_range();
    let params: Vec<ast::Param> = method.param_list()?.params().collect();
    let is_static = method
        .modifier_list()
        .is_some_and(|it| it.has(SyntaxKind::STATIC_KW));
    let overrides = method.modifier_list().is_some_and(|it| {
        it.annotations()
            .any(|it| it.name().is_some_and(|it| it.text() == "Override"))
    });
    let returns = method.return_type()?.syntax().text().to_string();
    if name == "equals" && params.len() == 1 && returns == "boolean" && !is_static && !overrides {
        let Some(hir::BodyId::Method(id)) = view.body_of(method.syntax()) else {
            return None;
        };
        let data = hir::class_data(view.db, id.class)?;
        let takes_object = data.methods_named("equals").any(|(idx, _)| {
            let method = MethodId {
                class: id.class,
                idx,
            };
            matches!(hir::method_sig(view.db, method).params.as_slice(), [one]
                if *one == Ty::object(view.db, view.platform))
        });
        if params[0].ty()?.syntax().text() != "Object"
            && !takes_object
            && data.kind != hir::ClassKind::Record
        {
            warn(out, at, DiagnosticCode::CovariantEquals, "`equals()` with this parameter doesn't override `equals(Object)`, so collections never call it");
        }
        return Some(());
    }
    let body = method.body()?;
    if name == "compare" && params.len() == 2 && returns == "int" && !is_static {
        let names = [
            params[0].name()?.text().to_string(),
            params[1].name()?.text().to_string(),
        ];
        let class = method.syntax().ancestors().find_map(|it| {
            ast::TypeDecl::cast(it.clone())
                .map(|it| {
                    it.implements_clause()
                        .map(|it| it.syntax().text().to_string())
                })
                .or_else(|| {
                    ast::NewExpr::cast(it)
                        .map(|it| it.ty().map(|it| it.syntax().text().to_string()))
                })
        })??;
        if class.contains("Comparator") {
            check_comparator(body.syntax(), names, &returned(&body), at, out);
        }
        return Some(());
    }
    check_accessor(view, method, &body, &name, &params, is_static, out)
}

/// `getName()` that returns the field `title`, though there is a field `name`.
fn check_accessor(
    view: &View<'_>,
    method: &ast::MethodDecl,
    body: &ast::Block,
    name: &str,
    params: &[ast::Param],
    is_static: bool,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let sets = name.starts_with("set");
    let property = match (sets, params.len()) {
        (true, 1) => name.strip_prefix("set"),
        (false, 0) => name.strip_prefix("get").or_else(|| name.strip_prefix("is")),
        _ => None,
    }?;
    let first = property.chars().next().filter(|it| it.is_uppercase())?;
    let mut statements = body.statements();
    let (Some(only), None) = (statements.next(), statements.next()) else {
        return None;
    };
    let used = match (&only, sets) {
        (ast::Stmt::ReturnStmt(it), false) => it.expr()?,
        (ast::Stmt::ExprStmt(it), true) => {
            let ast::Expr::AssignExpr(assign) = it.expr()? else {
                return None;
            };
            if squeezed(assign.rhs()?.syntax()) != params[0].name()?.text().as_str() {
                return None;
            }
            assign.lhs()?
        }
        _ => return None,
    };
    let used = match used {
        ast::Expr::NameExpr(it) => it.name_ref()?.text().to_string(),
        ast::Expr::FieldAccess(it) if matches!(it.receiver(), Some(ast::Expr::ThisExpr(_))) => {
            it.name_ref()?.text().to_string()
        }
        _ => return None,
    };
    let expected = format!("{}{}", first.to_lowercase(), &property[first.len_utf8()..]);
    if used.eq_ignore_ascii_case(property)
        || used.eq_ignore_ascii_case(name)
        || used
            .trim_start_matches(['_', 'm'])
            .eq_ignore_ascii_case(property)
    {
        return None;
    }
    let hir::BodyId::Method(id) = view.body_of(method.syntax())? else {
        return None;
    };
    let data = hir::class_data(view.db, id.class)?;
    let (_, right) = data.field_named(&expected)?;
    let (_, wrong) = data.field_named(&used)?;
    if right.ty != wrong.ty
        || right.flags.is_static() != is_static
        || wrong.flags.is_static() != is_static
    {
        return None;
    }
    warn(
        out,
        method.name()?.syntax().text_range(),
        DiagnosticCode::SuspiciousAccessor,
        format!("`{name}()` uses the field `{used}`, not `{expected}`"),
    );
    Some(())
}

pub(crate) fn mistakes(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let mut current: Option<(hir::BodyId, Context<'_, '_>)> = None;
    for node in view.nodes() {
        if node.kind() == SyntaxKind::METHOD_DECL {
            if let Some(method) = ast::MethodDecl::cast(node.clone()) {
                check_method(view, &method, out);
            }
            continue;
        }
        if !matches!(
            node.kind(),
            SyntaxKind::METHOD_CALL
                | SyntaxKind::FIELD_ACCESS
                | SyntaxKind::NEW_EXPR
                | SyntaxKind::BINARY_EXPR
                | SyntaxKind::ASSIGN_EXPR
                | SyntaxKind::VARIABLE_DECLARATOR
                | SyntaxKind::RETURN_STMT
                | SyntaxKind::ARRAY_ACCESS
                | SyntaxKind::CAST_EXPR
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::BLOCK
        ) {
            continue;
        }
        let Some(body) = view.body_of(&node) else {
            continue;
        };
        if current.as_ref().is_none_or(|it| it.0 != body) {
            current = Some((
                body,
                Context {
                    view,
                    result: view.infer(body),
                },
            ));
        }
        let Some((_, cx)) = &current else { continue };
        match node.kind() {
            SyntaxKind::METHOD_CALL => {
                ast::MethodCall::cast(node).and_then(|it| check_call(cx, &it, out))
            }
            SyntaxKind::FIELD_ACCESS => {
                ast::FieldAccess::cast(node).and_then(|it| check_field(cx, &it, out))
            }
            SyntaxKind::NEW_EXPR => ast::NewExpr::cast(node).and_then(|it| check_new(cx, &it, out)),
            SyntaxKind::BINARY_EXPR => {
                ast::BinaryExpr::cast(node).and_then(|it| check_binary(cx, &it, out))
            }
            SyntaxKind::ASSIGN_EXPR => {
                ast::AssignExpr::cast(node).and_then(|it| check_assign(cx, &it, out))
            }
            SyntaxKind::VARIABLE_DECLARATOR => ast::VariableDeclarator::cast(node).and_then(|it| {
                let value = it.initializer()?;
                if value.syntax().text() != "null" {
                    return None;
                }
                let ty = match cx.result.local_at_decl(it.name()?.syntax().text_range()) {
                    Some(local) => {
                        // Set later, as in a `try`.
                        let scope = it
                            .syntax()
                            .ancestors()
                            .find(|it| it.kind() == SyntaxKind::BLOCK)?;
                        let local = cx.result.local(local);
                        if is_written(&scope, &local.name) {
                            return None;
                        }
                        local.ty.clone()
                    }
                    None => view.resolve_type(&ast::FieldDecl::cast(it.syntax().parent()?)?.ty()?),
                };
                null_for_optional(cx, &value, Some(&ty), out)
            }),
            SyntaxKind::RETURN_STMT => {
                ast::ReturnStmt::cast(node).and_then(|it| check_return(cx, &it, out))
            }
            SyntaxKind::ARRAY_ACCESS => {
                ast::ArrayAccess::cast(node).and_then(|it| check_index(cx, &it, out))
            }
            SyntaxKind::CAST_EXPR => {
                ast::CastExpr::cast(node).and_then(|it| check_cast(cx, &it, out))
            }
            SyntaxKind::LAMBDA_EXPR => {
                ast::LambdaExpr::cast(node).and_then(|it| check_lambda(cx, &it, out))
            }
            _ => ast::Block::cast(node).map(|it| check_overwritten(cx, &it, out)),
        };
    }
}
