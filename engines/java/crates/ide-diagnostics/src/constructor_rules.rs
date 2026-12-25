//! 构造器调用的位置：`this(...)` / `super(...)` 只能是构造器体的顶层语句（javac 的
//! `ctor.calls.not.allowed.here`），枚举的构造器不能调用 `super(...)`，显式调用之前不能
//! `return`，显式调用和它之前的语句里不能引用 `this` / `super`；另外 `this` 不能被赋值。
//! 只看语法。方法、初始化块、lambda 里的显式调用是 javac 的另一种错误，这里不管。

use base_db::{Db, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

pub(crate) fn constructor_rules(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    if crate::view::has_unusual_escape(db, file) {
        return;
    }
    assignments_to_this(node, out);
    // 局部类和匿名类的构造器不是单独的体，在外层的体里一起检查
    for ctor in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::CONSTRUCTOR_DECL)
    {
        constructor_body(&ctor, out);
    }
}

fn constructor_body(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let Some(ctor) = ast::ConstructorDecl::cast(node.clone()) else {
        return;
    };
    let Some(block) = ctor.body() else {
        return;
    };
    let in_enum = node
        .parent()
        .and_then(|body| body.parent())
        .is_some_and(|decl| decl.kind() == SyntaxKind::ENUM_DECL);
    let top_level = |call: &SyntaxNode| {
        call.parent()
            .filter(|stmt| stmt.kind() == SyntaxKind::EXPR_STMT)
            .and_then(|stmt| stmt.parent())
            .is_some_and(|parent| parent == *block.syntax())
    };
    let mut first_call: Option<TextRange> = None;
    for call in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL && owner_is(n, node))
    {
        let message = if !top_level(&call) {
            base_db::trs!(
                "显式构造器调用只能是构造器体的顶层语句",
                "An explicit constructor invocation must be a statement of the constructor body itself"
            )
        } else {
            first_call.get_or_insert(call.text_range());
            if !(in_enum
                && ast::ExplicitConstructorCall::cast(call.clone()).is_some_and(|c| c.is_super()))
            {
                continue;
            }
            base_db::trs!(
                "枚举的构造器不能调用 `super(...)`",
                "An enum constructor cannot call `super(...)`"
            )
        };
        out.push(error(
            call.text_range(),
            DiagnosticCode::MisplacedConstructorCall,
            message,
        ));
    }
    let Some(first_call) = first_call else {
        return;
    };
    early_references(node, first_call, out);
    for ret in node.descendants().filter(|n| {
        n.kind() == SyntaxKind::RETURN_STMT
            && n.text_range().end() <= first_call.start()
            && owner_is(n, node)
    }) {
        out.push(error(
            ret.text_range(),
            DiagnosticCode::MisplacedJump,
            base_db::trs!(
                "显式构造器调用之前不能 `return`",
                "`return` is not allowed before the explicit constructor invocation"
            ),
        ));
    }
}

/// 显式构造器调用和它之前的语句里（lambda 里也算），不带限定的 `this` / `super` 引用了还没构造好的
/// 对象（javac 的 `cant.ref.before.ctor.called`）。Java 25 允许在调用之前用 `this.x = ...` 给字段
/// 赋值，不报；只用简单名的字段和方法要解析名字，这里不管。
fn early_references(node: &SyntaxNode, call: TextRange, out: &mut Vec<Diagnostic>) {
    for reference in node.descendants().filter(|n| {
        n.text_range().end() <= call.end()
            // 显式调用自己的 `this` / `super` 关键字也是这两种节点
            && n.parent().is_some_and(|p| p.kind() != SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
            && match n.kind() {
                SyntaxKind::THIS_EXPR => {
                    ast::ThisExpr::cast(n.clone()).is_some_and(|t| t.qualifier().is_none())
                }
                SyntaxKind::SUPER_EXPR => {
                    ast::SuperExpr::cast(n.clone()).is_some_and(|t| t.qualifier().is_none())
                }
                _ => false,
            }
    }) {
        let owner = reference.ancestors().skip(1).find(|a| {
            matches!(
                a.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::FIELD_DECL
            )
        });
        // 给 `this` 赋值已经在 assignments_to_this 报过
        if owner.as_ref() != Some(node)
            || field_assignment(&reference)
            || in_rejected_statement(&reference)
            || out.iter().any(|d| d.range == reference.text_range())
        {
            continue;
        }
        out.push(error(
            reference.text_range(),
            DiagnosticCode::StaticContext,
            base_db::trs!(
                "显式构造器调用完成之前不能引用 `this` / `super`",
                "Cannot reference `this` or `super` before the explicit constructor invocation completes"
            ),
        ));
    }
}

/// `this.x = ...`（可以套括号）。
fn field_assignment(this: &SyntaxNode) -> bool {
    let up = |n: SyntaxNode| {
        let mut n = n;
        while let Some(p) = n.parent().filter(|p| p.kind() == SyntaxKind::PAREN_EXPR) {
            n = p;
        }
        n
    };
    let operand = up(this.clone());
    let Some(access) = operand.parent().and_then(ast::FieldAccess::cast) else {
        return false;
    };
    if access.receiver().map(|r| r.syntax().clone()) != Some(operand) {
        return false;
    }
    let target = up(access.syntax().clone());
    target
        .parent()
        .and_then(ast::AssignExpr::cast)
        .is_some_and(|a| {
            a.lhs().map(|l| l.syntax().clone()) == Some(target.clone())
                && a.op_token().is_some_and(|t| t.kind() == SyntaxKind::EQ)
        })
}

/// `this = ...`、`this += ...`、`this++`，`this` 可以带限定、套括号。
fn assignments_to_this(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for this in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::THIS_EXPR)
    {
        let mut operand = this.clone();
        while let Some(parent) = operand
            .parent()
            .filter(|p| p.kind() == SyntaxKind::PAREN_EXPR)
        {
            operand = parent;
        }
        let Some(parent) = operand.parent() else {
            continue;
        };
        let assigned = match parent.kind() {
            SyntaxKind::ASSIGN_EXPR => {
                parent
                    .children()
                    .find(|c| ast::Expr::can_cast(c.kind()))
                    .as_ref()
                    == Some(&operand)
            }
            SyntaxKind::POSTFIX_EXPR => true,
            SyntaxKind::UNARY_EXPR => parent
                .children_with_tokens()
                .any(|t| matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)),
            _ => false,
        };
        if assigned && !in_rejected_statement(&this) {
            out.push(error(
                this.text_range(),
                DiagnosticCode::AssignToFinal,
                base_db::trs!("不能给 `this` 赋值", "Cannot assign to `this`"),
            ));
        }
    }
}

/// `n` 所在的方法、构造器、初始化块、lambda 或类体是 `owner`。
fn owner_is(n: &SyntaxNode, owner: &SyntaxNode) -> bool {
    n.ancestors()
        .skip(1)
        .find(|a| {
            matches!(
                a.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
                    | SyntaxKind::LAMBDA_EXPR
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::FIELD_DECL
            )
        })
        .is_some_and(|a| a == *owner)
}

/// 所在的表达式语句本身不是语句（如 `this;`、`-(this = null);`）：javac 只报 `not.stmt`（见 `not_a_statement`）。
fn in_rejected_statement(node: &SyntaxNode) -> bool {
    node.ancestors()
        .filter_map(ast::ExprStmt::cast)
        .any(|stmt| crate::typeck::is_not_a_statement(&stmt))
}

fn error(range: TextRange, code: DiagnosticCode, message: &str) -> Diagnostic {
    Diagnostic {
        range,
        message: message.to_owned(),
        severity: Severity::Error,
        code,
        unused: false,
    }
}
