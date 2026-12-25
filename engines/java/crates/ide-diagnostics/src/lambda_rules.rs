//! lambda 写在了没有目标类型的位置（javac 的 `unexpected.lambda`）：方法调用、字段访问、
//! 方法引用和数组访问的接收者、运算符和 `instanceof` 的操作数、`synchronized` 的锁、switch 的选择器、增强 for
//! 的被迭代对象、`throw` 的值。外面可以套括号。

use base_db::{Db, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

pub(crate) fn lambda_rules(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    if crate::view::has_unusual_escape(db, file) {
        return;
    }
    for lambda in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::LAMBDA_EXPR)
    {
        if no_target(&lambda) && !in_yield_call(&lambda) && !in_rejected_statement(&lambda) {
            out.push(Diagnostic {
                range: lambda.text_range(),
                message: base_db::trs!(
                    "这里不能写 lambda 表达式",
                    "Lambda expression not expected here"
                )
                .to_owned(),
                severity: Severity::Error,
                code: DiagnosticCode::MisplacedLambda,
                unused: false,
            });
        }
    }
}

/// 所在的表达式语句本身不是语句（如 `-(() -> 1);`）：javac 只报 `not.stmt`（见 `not_a_statement`）。
fn in_rejected_statement(lambda: &SyntaxNode) -> bool {
    lambda
        .ancestors()
        .filter_map(ast::ExprStmt::cast)
        .any(|stmt| crate::typeck::is_not_a_statement(&stmt))
}

/// lambda（连同外面的括号）所在的位置没有目标类型。
fn no_target(lambda: &SyntaxNode) -> bool {
    let mut child = lambda.clone();
    let Some(parent) = lambda.ancestors().skip(1).find(|a| {
        let paren = a.kind() == SyntaxKind::PAREN_EXPR;
        if paren {
            child = a.clone();
        }
        !paren
    }) else {
        return false;
    };
    let first_expr = || {
        parent
            .children()
            .find(|c| ast::Expr::can_cast(c.kind()))
            .as_ref()
            == Some(&child)
    };
    match parent.kind() {
        // 作为实参时 `child` 在 ARG_LIST 里，父节点不是调用
        SyntaxKind::METHOD_CALL
        | SyntaxKind::FIELD_ACCESS
        | SyntaxKind::METHOD_REF
        | SyntaxKind::ARRAY_ACCESS
        | SyntaxKind::INSTANCEOF_EXPR => first_expr(),
        SyntaxKind::UNARY_EXPR
        | SyntaxKind::POSTFIX_EXPR
        | SyntaxKind::BINARY_EXPR
        | SyntaxKind::SYNCHRONIZED_STMT
        | SyntaxKind::THROW_STMT => true,
        SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR => first_expr(),
        // 增强 for 的被迭代对象是最后一个表达式子节点（前面是循环变量的声明）
        SyntaxKind::FOREACH_STMT => {
            parent
                .children()
                .filter(|c| ast::Expr::can_cast(c.kind()))
                .last()
                .as_ref()
                == Some(&child)
        }
        _ => false,
    }
}

/// 在 switch 表达式外面的 `yield (...)`：Java 14 以前它是对 `yield` 方法的调用，语法树却把
/// 实参的括号当成了 `yield` 语句的值，lambda 看起来像接收者。
fn in_yield_call(lambda: &SyntaxNode) -> bool {
    lambda
        .ancestors()
        .find(|a| a.kind() == SyntaxKind::YIELD_STMT)
        .is_some_and(|stmt| {
            !stmt
                .ancestors()
                .take_while(|a| {
                    !matches!(a.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY)
                })
                .any(|a| a.kind() == SyntaxKind::SWITCH_EXPR)
        })
}
