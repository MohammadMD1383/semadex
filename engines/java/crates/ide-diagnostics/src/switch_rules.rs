//! switch 的结构规则（JLS 14.11、15.28）：
//!
//! - switch 表达式没有分支、没有任何结果表达式；
//! - switch 表达式的规则块（`case x -> { .. }`）或最后一组语句能正常结束；
//! - 同一个 switch 里混用 `case x:` 和 `case x ->`；
//! - `yield` 不在 switch 表达式里，`return`、`break`、`continue` 跳出 switch 表达式。
//!
//! 能否正常结束沿用 [`flow`] 的保守分析，只在它建模精确的语句上判断（见 [`completes`]）。

use base_db::{Db, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{flow, Diagnostic, DiagnosticCode, Severity};

fn error(range: TextRange, code: DiagnosticCode, message: String) -> Diagnostic {
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code,
        unused: false,
    }
}

/// `node` 往外最近的 switch 表达式、lambda、类体或成员声明。
fn innermost_owner(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().skip(1).find(|a| {
        matches!(
            a.kind(),
            SyntaxKind::SWITCH_EXPR
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::CLASS_BODY
                | SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::INITIALIZER_BLOCK
                | SyntaxKind::FIELD_DECL
        )
    })
}

pub(crate) fn in_switch_expr(node: &SyntaxNode) -> bool {
    innermost_owner(node).is_some_and(|o| o.kind() == SyntaxKind::SWITCH_EXPR)
}

/// `return` 外面有方法、构造器或 lambda。没有时 javac 只报 `return outside method`（`misplaced_returns`）。
fn in_callable(node: &SyntaxNode) -> bool {
    node.ancestors()
        .skip(1)
        .take_while(|a| {
            !matches!(
                a.kind(),
                SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT
            )
        })
        .any(|a| {
            matches!(
                a.kind(),
                SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::LAMBDA_EXPR
            )
        })
}

pub(crate) fn switch_rules(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    // switch 表达式、箭头标签和 `yield` 从 Java 14 开始才有，之前的版本另有特性诊断
    if crate::language_level::language_level(db, file).is_some_and(|level| level < 14)
        || crate::view::has_unusual_escape(db, file)
    {
        return;
    }
    for n in node.descendants() {
        match n.kind() {
            SyntaxKind::SWITCH_STMT => mixed_case_kinds(&n, out),
            SyntaxKind::SWITCH_EXPR => {
                mixed_case_kinds(&n, out);
                switch_expression(&n, out);
            }
            SyntaxKind::YIELD_STMT => yield_outside(&n, out),
            SyntaxKind::RETURN_STMT if in_switch_expr(&n) && in_callable(&n) => out.push(error(
                n.text_range(),
                DiagnosticCode::MisplacedJump,
                base_db::trs!(
                    "不能用 `return` 跳出 switch 表达式",
                    "Attempt to `return` out of a switch expression"
                )
                .to_owned(),
            )),
            SyntaxKind::BREAK_STMT | SyntaxKind::CONTINUE_STMT => jump_out(&n, out),
            _ => {}
        }
    }
}

fn cases(switch: &SyntaxNode) -> Vec<ast::SwitchCase> {
    switch
        .children()
        .find_map(ast::SwitchBlock::cast)
        .map(|b| b.cases().collect())
        .unwrap_or_default()
}

/// javac 在第一个和第一个分支写法不同的分支处报 `switch.mixing.case.types`。
fn mixed_case_kinds(switch: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let cases = cases(switch);
    let Some(first) = cases.first() else { return };
    if let Some(other) = cases.iter().find(|c| c.is_arrow() != first.is_arrow()) {
        let range = other
            .label()
            .map_or_else(|| other.syntax().text_range(), |l| l.syntax().text_range());
        out.push(error(
            range,
            DiagnosticCode::InvalidSwitch,
            base_db::trs!(
                "同一个 switch 里混用了 `case ... :` 和 `case ... ->`",
                "Different case kinds used in the switch"
            )
            .to_owned(),
        ));
    }
}

fn switch_keyword(switch: &SyntaxNode) -> TextRange {
    switch
        .first_token()
        .map_or_else(|| switch.text_range(), |t| t.text_range())
}

fn switch_expression(switch: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let cases = cases(switch);
    if cases.is_empty() {
        out.push(error(
            switch_keyword(switch),
            DiagnosticCode::InvalidSwitch,
            base_db::trs!(
                "switch 表达式没有任何分支",
                "Switch expression does not have any case clauses"
            )
            .to_owned(),
        ));
        return;
    }
    let rule_results = cases
        .iter()
        .any(|c| c.is_arrow() && c.statements().any(|s| matches!(s, ast::Stmt::ExprStmt(_))));
    let yields = switch.descendants().any(|n| {
        n.kind() == SyntaxKind::YIELD_STMT && innermost_owner(&n).as_ref() == Some(switch)
    });
    if !rule_results && !yields {
        out.push(error(
            switch_keyword(switch),
            DiagnosticCode::InvalidSwitch,
            base_db::trs!(
                "switch 表达式没有任何结果表达式",
                "Switch expression does not have any result expressions"
            )
            .to_owned(),
        ));
    }
    for (i, case) in cases.iter().enumerate() {
        if case.is_arrow() {
            // 规则的体是块时，块不能正常结束（表达式和 `throw` 不用看）
            let Some(block) = case.statements().find_map(|s| match s {
                ast::Stmt::Block(b) => Some(b),
                _ => None,
            }) else {
                continue;
            };
            if completes(block.syntax(), || flow::block_completes(&block)) {
                let range = block
                    .r_curly_token()
                    .map_or_else(|| block.syntax().text_range(), |t| t.text_range());
                out.push(error(
                    range,
                    DiagnosticCode::InvalidSwitch,
                    base_db::trs!(
                        "switch 规则没有给出值就结束了",
                        "Switch rule completes without providing a value"
                    )
                    .to_owned(),
                ));
            }
        } else if i + 1 == cases.len()
            && completes(case.syntax(), || flow::stmts_complete(case.statements()))
        {
            let range = switch
                .children()
                .find_map(ast::SwitchBlock::cast)
                .and_then(|b| b.syntax().last_token())
                .map_or_else(|| switch.text_range(), |t| t.text_range());
            out.push(error(
                range,
                DiagnosticCode::InvalidSwitch,
                base_db::trs!(
                    "switch 表达式没有给出值就结束了",
                    "Switch expression completes without providing a value"
                )
                .to_owned(),
            ));
        }
    }
}

/// 确定能正常结束。[`flow::block_completes`] 不带入解析出的常量（`static final boolean` 的循环条件），
/// 也不看 switch 语句是否穷尽，含有循环、switch 语句或带标签的语句时不判断；增强 for 总能正常结束，
/// 不受影响。
fn completes(scope: &SyntaxNode, analyze: impl FnOnce() -> Option<bool>) -> bool {
    let mut walk = scope.preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(n) = event else {
            continue;
        };
        match n.kind() {
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY => walk.skip_subtree(),
            SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::SWITCH_STMT
            | SyntaxKind::LABELED_STMT => return false,
            _ => {}
        }
    }
    analyze() == Some(true)
}

fn yield_outside(stmt: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    if in_switch_expr(stmt) {
        return;
    }
    let qualify = ast::YieldStmt::cast(stmt.clone())
        .and_then(|y| y.expr())
        .is_some_and(|e| matches!(e, ast::Expr::ParenExpr(_)));
    let message = if qualify {
        base_db::trs!(
            "`yield` 不在 switch 表达式里（要调用名为 yield 的方法，请加上接收者或类名限定）",
            "`yield` outside of a switch expression (to call a method named `yield`, qualify it with a receiver or type name)"
        )
    } else {
        base_db::trs!(
            "`yield` 不在 switch 表达式里",
            "`yield` outside of a switch expression"
        )
    };
    out.push(error(
        stmt.text_range(),
        DiagnosticCode::MisplacedJump,
        message.to_owned(),
    ));
}

/// `break` / `continue` 跳出 switch 表达式（javac 的 `findJumpTargetNoError`）：往外找跳转目标，
/// 途中经过 switch 表达式就记下错误。和 javac 一样，不带标签的 `break` 最后落到外层 switch
/// 语句的分支里时不报。
fn jump_out(jump: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let is_break = jump.kind() == SyntaxKind::BREAK_STMT;
    let label = if is_break {
        ast::BreakStmt::cast(jump.clone()).and_then(|b| b.label())
    } else {
        ast::ContinueStmt::cast(jump.clone()).and_then(|c| c.label())
    };
    let mut crossed = false;
    // 标签不存在时 javac 报的是 `undef.label`
    let mut found_label = false;
    let mut child = jump.clone();
    for ancestor in jump.ancestors().skip(1) {
        let kind = ancestor.kind();
        match kind {
            // 选择器在 switch 表达式之外求值，只有分支里的跳转会跳出它
            SyntaxKind::SWITCH_EXPR if child.kind() == SyntaxKind::SWITCH_BLOCK => crossed = true,
            SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::CLASS_BODY
            | SyntaxKind::METHOD_DECL
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::INITIALIZER_BLOCK
            | SyntaxKind::FIELD_DECL => break,
            _ => {}
        }
        match &label {
            Some(label) => {
                let found = ast::LabeledStmt::cast(ancestor.clone())
                    .and_then(|l| l.label())
                    .is_some_and(|l| l.text() == label.text());
                if found {
                    found_label = true;
                    break;
                }
            }
            None => {
                // switch 语句的选择器不在它的作用域里，只有分支里的跳转以它为目标
                if is_break
                    && kind == SyntaxKind::SWITCH_STMT
                    && child.kind() == SyntaxKind::SWITCH_BLOCK
                {
                    return;
                }
                // 循环的条件、初始化和被遍历的表达式不在循环里，只有循环体里的跳转以它为目标；
                // `for` 的更新部分其实也算，这里按不算处理，只会少报
                let is_loop = matches!(
                    kind,
                    SyntaxKind::FOR_STMT
                        | SyntaxKind::FOREACH_STMT
                        | SyntaxKind::WHILE_STMT
                        | SyntaxKind::DO_WHILE_STMT
                );
                if is_loop
                    && ancestor
                        .children()
                        .filter(|c| ast::Stmt::can_cast(c.kind()))
                        .last()
                        .as_ref()
                        == Some(&child)
                {
                    break;
                }
            }
        }
        child = ancestor;
    }
    if !crossed || (label.is_some() && !found_label) {
        return;
    }
    let message = if is_break {
        base_db::trs!(
            "不能用 `break` 跳出 switch 表达式",
            "Attempt to `break` out of a switch expression"
        )
    } else {
        base_db::trs!(
            "不能用 `continue` 跳出 switch 表达式",
            "Attempt to `continue` out of a switch expression"
        )
    };
    out.push(error(
        jump.text_range(),
        DiagnosticCode::MisplacedJump,
        message.to_owned(),
    ));
}
