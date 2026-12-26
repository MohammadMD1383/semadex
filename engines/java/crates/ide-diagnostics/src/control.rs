//! semadex: loops, `try`, `synchronized` and `assert` that don't work the way
//! they are written: a `return` in `finally`, a loop that never comes to a
//! second round, a lock that stays locked after an exception.

use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{
    mistakes::{is_plain, runs_here, squeezed, warn, without_parens, written_name, Context},
    view::View,
    Diagnostic, DiagnosticCode,
};

const LOOPS: &[SyntaxKind] = &[
    SyntaxKind::FOR_STMT,
    SyntaxKind::FOREACH_STMT,
    SyntaxKind::WHILE_STMT,
    SyntaxKind::DO_WHILE_STMT,
];

fn label_of(jump: &SyntaxNode) -> Option<String> {
    let label = match jump.kind() {
        SyntaxKind::BREAK_STMT => ast::BreakStmt::cast(jump.clone())?.label(),
        SyntaxKind::CONTINUE_STMT => ast::ContinueStmt::cast(jump.clone())?.label(),
        _ => None,
    };
    label.map(|it| it.text().to_string())
}

/// Whether a `break` or `continue` goes to something around `within`.
fn jumps_out(jump: &SyntaxNode, within: &SyntaxNode) -> bool {
    let inside = jump.ancestors().skip(1).take_while(|it| it != within);
    if let Some(label) = label_of(jump) {
        return !inside
            .filter_map(ast::LabeledStmt::cast)
            .any(|it| it.label().is_some_and(|it| it.text() == label.as_str()));
    }
    let is_break = jump.kind() == SyntaxKind::BREAK_STMT;
    let mut inside = inside;
    !inside.any(|it| {
        LOOPS.contains(&it.kind())
            || is_break && matches!(it.kind(), SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR)
    })
}

/// `return`, `throw` or a jump in `finally`: the exception on its way is lost.
fn check_finally(finally: &ast::FinallyClause, out: &mut Vec<Diagnostic>) -> Option<()> {
    let body = finally.body()?;
    for node in runs_here(body.syntax()) {
        let what = match node.kind() {
            SyntaxKind::RETURN_STMT => "return",
            SyntaxKind::THROW_STMT => {
                // One that a `try` in here may catch stays in here.
                let caught = node
                    .ancestors()
                    .take_while(|it| it != body.syntax())
                    .any(|it| it.kind() == SyntaxKind::TRY_STMT);
                if caught {
                    continue;
                }
                "throw"
            }
            SyntaxKind::BREAK_STMT if jumps_out(&node, body.syntax()) => "break",
            SyntaxKind::CONTINUE_STMT if jumps_out(&node, body.syntax()) => "continue",
            _ => continue,
        };
        let range = node.first_token()?.text_range();
        // `if (failure != null) throw failure;` tells about the first one.
        if what == "throw"
            && node
                .ancestors()
                .take_while(|it| it != body.syntax())
                .any(|it| it.kind() == SyntaxKind::IF_STMT)
        {
            continue;
        }
        warn(
            out,
            range,
            DiagnosticCode::AbruptFinally,
            format!(
                "`{what}` in `finally` discards the exception or the result of the `try` block"
            ),
        );
    }
    Some(())
}

/// The last `catch` clauses when all they do is throw what they caught.
fn check_rethrows(stmt: &ast::TryStmt, out: &mut Vec<Diagnostic>) {
    let clauses: Vec<ast::CatchClause> = stmt.catch_clauses().collect();
    for clause in clauses.iter().rev() {
        let only = clause.body().and_then(|it| {
            let mut statements = it.statements();
            match (statements.next(), statements.next()) {
                (Some(ast::Stmt::ThrowStmt(it)), None) => it.expr(),
                _ => None,
            }
        });
        let name = clause.param().and_then(|it| it.name()).map(|it| it.text());
        let rethrows = matches!((only, name), (Some(ast::Expr::NameExpr(value)), Some(name)) if value.syntax().text() == name.as_str());
        // A comment there says why.
        let explained = clause
            .syntax()
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|it| it.kind().is_trivia() && it.kind() != SyntaxKind::WHITESPACE);
        if !rethrows || explained {
            return;
        }
        if let Some(param) = clause.param() {
            warn(
                out,
                param.syntax().text_range(),
                DiagnosticCode::CatchRethrows,
                "The caught exception is only thrown again, so the `catch` does nothing",
            );
        }
    }
}

/// A loop of which the last statement always leaves it.
fn check_runs_once(node: &SyntaxNode, body: &ast::Stmt, out: &mut Vec<Diagnostic>) -> Option<()> {
    let ast::Stmt::Block(block) = body else {
        return None;
    };
    let last = block.statements().last()?;
    let leaves = matches!(
        last.syntax().kind(),
        SyntaxKind::RETURN_STMT | SyntaxKind::THROW_STMT | SyntaxKind::BREAK_STMT
    );
    if !leaves {
        return None;
    }
    let goes_on = runs_here(body.syntax())
        .any(|it| it.kind() == SyntaxKind::CONTINUE_STMT && jumps_out(&it, body.syntax()));
    // `while (true)` with a `break` at its end is a block to jump out of.
    let endless = match node.kind() {
        SyntaxKind::WHILE_STMT => ast::WhileStmt::cast(node.clone())?
            .condition()
            .is_some_and(|it| without_parens(it).syntax().text() == "true"),
        SyntaxKind::FOR_STMT => ast::ForStmt::cast(node.clone())?.condition().is_none(),
        _ => false,
    };
    if goes_on || endless {
        return None;
    }
    warn(
        out,
        node.first_token()?.text_range(),
        DiagnosticCode::LoopRunsOnce,
        "The loop never comes to a second round: its last statement always leaves it",
    );
    Some(())
}

/// By how much a loop changes its variable: only the sign counts.
fn direction(update: &ast::Expr) -> Option<i64> {
    let text = squeezed(update.syntax());
    if text.contains("++") {
        return Some(1);
    }
    if text.contains("--") {
        return Some(-1);
    }
    let ast::Expr::AssignExpr(assign) = update else {
        return None;
    };
    let by: i64 = assign.rhs()?.syntax().text().to_string().parse().ok()?;
    match assign.op_token()?.kind() {
        SyntaxKind::PLUS_EQ if by > 0 => Some(1),
        SyntaxKind::MINUS_EQ if by > 0 => Some(-1),
        _ => None,
    }
}

/// `for (int i = 0; i < n; i--)`.
fn check_direction(stmt: &ast::ForStmt, out: &mut Vec<Diagnostic>) -> Option<()> {
    let ast::Expr::BinaryExpr(condition) = without_parens(stmt.condition()?) else {
        return None;
    };
    let mut updates = stmt.update()?.exprs();
    let (Some(update), None) = (updates.next(), updates.next()) else {
        return None;
    };
    let name = written_name(update.syntax())?;
    let is_variable =
        |it: Option<ast::Expr>| it.is_some_and(|it| it.syntax().text() == name.as_str());
    let grows = match (
        condition.op_kind()?,
        is_variable(condition.lhs()),
        is_variable(condition.rhs()),
    ) {
        (SyntaxKind::LT | SyntaxKind::LT_EQ, true, false)
        | (SyntaxKind::GT | SyntaxKind::GT_EQ, false, true) => 1,
        (SyntaxKind::GT | SyntaxKind::GT_EQ, true, false)
        | (SyntaxKind::LT | SyntaxKind::LT_EQ, false, true) => -1,
        _ => return None,
    };
    if direction(&update)? == grows {
        return None;
    }
    let body = stmt.body()?;
    let ends_otherwise = body.syntax().descendants().any(|it| {
        matches!(
            it.kind(),
            SyntaxKind::BREAK_STMT | SyntaxKind::RETURN_STMT | SyntaxKind::THROW_STMT
        ) || written_name(&it).as_deref() == Some(&*name)
    });
    // The bound may be what changes.
    let bound = if is_variable(condition.lhs()) {
        condition.rhs()
    } else {
        condition.lhs()
    }?;
    let bound_changes = body
        .syntax()
        .descendants()
        .any(|it| written_name(&it).as_deref() == Some(&*squeezed(bound.syntax())));
    if ends_otherwise || bound_changes {
        return None;
    }
    warn(
        out,
        update.syntax().text_range(),
        DiagnosticCode::WrongLoopDirection,
        format!("`{name}` moves away from where the loop ends"),
    );
    Some(())
}

/// Classes of which equal values may be one object for the whole program.
const SHARED: &[&str] = &[
    "java/lang/String",
    "java/lang/Boolean",
    "java/lang/Byte",
    "java/lang/Character",
    "java/lang/Short",
    "java/lang/Integer",
    "java/lang/Long",
    "java/lang/Float",
    "java/lang/Double",
    "java/util/Optional",
    "java/util/OptionalInt",
    "java/util/OptionalLong",
    "java/util/OptionalDouble",
];

fn check_synchronized(
    cx: &Context<'_, '_>,
    stmt: &ast::SynchronizedStmt,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let lock = without_parens(stmt.lock()?);
    let class = cx.class_of(cx.type_of(&lock)?)?;
    if SHARED.contains(&class.as_str()) || class.starts_with("java/time/") {
        // `new String("lock")` is an object of its own.
        let own = matches!(
            crate::mistakes::only_value(cx, &lock),
            Some(ast::Expr::NewExpr(_))
        );
        if !own {
            warn(
                out,
                lock.syntax().text_range(),
                DiagnosticCode::SyncOnSharedValue,
                format!(
                    "Any code with the same `{}` waits for this lock; use an object of your own",
                    class.rsplit('/').next()?
                ),
            );
        }
    }
    check_double_checked(cx, stmt, out)
}

/// `x == null`: the `x`.
fn null_checked(condition: Option<ast::Expr>) -> Option<ast::Expr> {
    let ast::Expr::BinaryExpr(it) = without_parens(condition?) else {
        return None;
    };
    if it.op_kind()? != SyntaxKind::EQ_EQ {
        return None;
    }
    let (lhs, rhs) = (it.lhs()?, it.rhs()?);
    if rhs.syntax().text() == "null" {
        Some(lhs)
    } else if lhs.syntax().text() == "null" {
        Some(rhs)
    } else {
        None
    }
}

fn check_double_checked(
    cx: &Context<'_, '_>,
    stmt: &ast::SynchronizedStmt,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let outer = stmt
        .syntax()
        .ancestors()
        .skip(1)
        .take(2)
        .find_map(ast::IfStmt::cast)?;
    let field = null_checked(outer.condition())?;
    let inner = stmt.body()?.statements().find_map(|it| match it {
        ast::Stmt::IfStmt(it) => Some(it),
        _ => None,
    })?;
    if squeezed(null_checked(inner.condition())?.syntax()) != squeezed(field.syntax()) {
        return None;
    }
    let name = match &field {
        ast::Expr::NameExpr(it) => it.name_ref()?,
        ast::Expr::FieldAccess(it) => it.name_ref()?,
        _ => return None,
    };
    let hir::Resolution::Field(id) = cx.result.resolution(name.syntax().text_range())? else {
        return None;
    };
    let flags = hir::field_flags(cx.view.db, *id)?;
    if flags.contains(hir::Modifiers::VOLATILE)
        || cx
            .type_of(&field)
            .and_then(|it| cx.class_of(it))
            .is_some_and(|it| SHARED.contains(&it.as_str()))
    {
        return None;
    }
    warn(
        out,
        field.syntax().text_range(),
        DiagnosticCode::DoubleCheckedLocking,
        format!("Another thread may see `{0}` before the object is complete: `{0}` has to be `volatile`", name.text()),
    );
    Some(())
}

fn check_waits(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let name = call.name_ref()?;
    let waits = match name.text().as_str() {
        "wait" => "java/lang/Object",
        "await" => "java/util/concurrent/locks/Condition",
        _ => return None,
    };
    if call.arg_list()?.args().next().is_some() || cx.called(call)?.1 != waits {
        return None;
    }
    let in_loop = call
        .syntax()
        .ancestors()
        .take_while(|it| {
            !matches!(
                it.kind(),
                SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
            )
        })
        .any(|it| LOOPS.contains(&it.kind()));
    if !in_loop {
        warn(
            out,
            name.syntax().text_range(),
            DiagnosticCode::WaitOutsideLoop,
            format!("`{}()` may return without a reason: call it in a loop that checks the condition again", name.text()),
        );
    }
    Some(())
}

/// `lock.lock(); work(); lock.unlock();` stays locked when `work()` throws.
fn check_lock(
    cx: &Context<'_, '_>,
    call: &ast::MethodCall,
    out: &mut Vec<Diagnostic>,
) -> Option<()> {
    let name = call.name_ref()?;
    if name.text() != "lock" || call.arg_list()?.args().next().is_some() {
        return None;
    }
    let receiver = call.receiver()?;
    let lock_type = cx.type_of(&receiver)?;
    if !cx.extends(lock_type, "java/util/concurrent/locks/Lock") {
        return None;
    }
    let stmt = call
        .syntax()
        .parent()
        .filter(|it| it.kind() == SyntaxKind::EXPR_STMT)?;
    let text = squeezed(receiver.syntax());
    let unlocks = |node: &SyntaxNode| {
        node.descendants()
            .filter_map(ast::MethodCall::cast)
            .any(|it| {
                it.name_ref().is_some_and(|it| it.text() == "unlock")
                    && it
                        .receiver()
                        .is_some_and(|it| squeezed(it.syntax()) == text)
            })
    };
    // Only when the same block unlocks it, as a plain statement.
    let mut between = Vec::new();
    let mut next = stmt.next_sibling();
    loop {
        let it = next?;
        if it.kind() == SyntaxKind::EXPR_STMT && unlocks(&it) {
            break;
        }
        if unlocks(&it) {
            return None;
        }
        next = it.next_sibling();
        between.push(it);
    }
    let may_throw = between.iter().any(|it| {
        runs_here(it).any(|it| matches!(it.kind(), SyntaxKind::METHOD_CALL | SyntaxKind::NEW_EXPR))
            && it.kind() != SyntaxKind::TRY_STMT
    });
    if may_throw {
        warn(
            out,
            name.syntax().text_range(),
            DiagnosticCode::LockNotReleased,
            format!("`{text}` stays locked when an exception comes before `unlock()`; put that into `finally`"),
        );
    }
    Some(())
}

/// `assert i++ > 0`: runs only with `-ea`.
fn check_assert(stmt: &ast::AssertStmt, out: &mut Vec<Diagnostic>) -> Option<()> {
    let condition = stmt.condition()?;
    for node in runs_here(condition.syntax()) {
        let changes = match node.kind() {
            // `assert enabled = true` finds out whether assertions run.
            SyntaxKind::ASSIGN_EXPR => {
                ast::AssignExpr::cast(node.clone())?.rhs()?.syntax().text() != "true"
            }
            _ => written_name(&node).is_some(),
        };
        if changes {
            warn(
                out,
                node.text_range(),
                DiagnosticCode::AssertionSideEffect,
                "This change only happens when assertions are switched on",
            );
        }
    }
    Some(())
}

pub(crate) fn control_flow(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for node in view.nodes() {
        match node.kind() {
            SyntaxKind::FINALLY_CLAUSE => {
                ast::FinallyClause::cast(node).and_then(|it| check_finally(&it, out))
            }
            SyntaxKind::TRY_STMT => ast::TryStmt::cast(node).map(|it| check_rethrows(&it, out)),
            SyntaxKind::WHILE_STMT => ast::WhileStmt::cast(node.clone())
                .and_then(|it| check_runs_once(&node, &it.body()?, out)),
            SyntaxKind::FOR_STMT => ast::ForStmt::cast(node.clone()).and_then(|it| {
                check_direction(&it, out);
                check_runs_once(&node, &it.body()?, out)
            }),
            SyntaxKind::ASSERT_STMT => {
                ast::AssertStmt::cast(node).and_then(|it| check_assert(&it, out))
            }
            SyntaxKind::SYNCHRONIZED_STMT => view.body_of(&node).and_then(|body| {
                let cx = Context {
                    view,
                    result: view.infer(body),
                };
                check_synchronized(&cx, &ast::SynchronizedStmt::cast(node)?, out)
            }),
            SyntaxKind::METHOD_CALL => ast::MethodCall::cast(node.clone()).and_then(|call| {
                let name = call.name_ref()?.text().to_string();
                if !matches!(name.as_str(), "wait" | "await" | "lock") {
                    return None;
                }
                let cx = Context {
                    view,
                    result: view.infer(view.body_of(&node)?),
                };
                if call.receiver().is_none_or(|it| is_plain(&it)) {
                    check_waits(&cx, &call, out);
                    check_lock(&cx, &call, out);
                }
                Some(())
            }),
            _ => None,
        };
    }
}
