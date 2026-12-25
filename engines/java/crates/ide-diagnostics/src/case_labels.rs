//! switch 的 case 标签（JLS 14.11.1，javac 的 `checkSwitchCaseStructure` 和标签的语法限制）：
//!
//! - `default` 只能跟在 `case null,` 后面；守卫（`when`）只能跟在模式后面；
//! - 守卫不能是常量 `false`；
//! - 同一个 `case` 里不能混用常量、`null` 和模式（`case null, 1`、`case 1, null`）；
//! - 带绑定变量的模式不能和别的标签写在一起，冒号形式的 switch 里也不能落入或落出这样的分支。
//!
//! 这些写法从 Java 21 起才有，之前的语言级别不检查。

use base_db::{Db, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

fn error(range: TextRange, message: &str) -> Diagnostic {
    Diagnostic {
        range,
        message: message.to_owned(),
        severity: Severity::Error,
        code: DiagnosticCode::InvalidCaseLabel,
        unused: false,
    }
}

/// `case` 后面的一个标签。
enum Item {
    Null(TextRange),
    Const(ast::Expr),
    Pattern(ast::Pattern),
    Default(TextRange),
}

impl Item {
    fn range(&self) -> TextRange {
        match self {
            Item::Null(range) | Item::Default(range) => *range,
            Item::Const(expr) => expr.syntax().text_range(),
            Item::Pattern(pattern) => pattern.syntax().text_range(),
        }
    }
}

/// `case` 标签按顺序的各项；单独的 `default` 标签返回空。
fn items(label: &ast::SwitchLabel) -> Vec<Item> {
    if !label
        .syntax()
        .children_with_tokens()
        .any(|e| e.kind() == SyntaxKind::CASE_KW)
    {
        return Vec::new();
    }
    label
        .syntax()
        .children_with_tokens()
        .filter_map(|element| match element {
            syntax::NodeOrToken::Token(token) if token.kind() == SyntaxKind::DEFAULT_KW => {
                Some(Item::Default(token.text_range()))
            }
            syntax::NodeOrToken::Token(_) => None,
            syntax::NodeOrToken::Node(node) => {
                if let Some(pattern) = ast::Pattern::cast(node.clone()) {
                    Some(Item::Pattern(pattern))
                } else {
                    let expr = ast::Expr::cast(node)?;
                    match &expr {
                        ast::Expr::Literal(literal)
                            if literal.kind() == Some(SyntaxKind::NULL_KW) =>
                        {
                            Some(Item::Null(expr.syntax().text_range()))
                        }
                        _ => Some(Item::Const(expr)),
                    }
                }
            }
        })
        .collect()
}

/// 模式或守卫里有具名的绑定变量（`_` 不算）。
fn has_bindings(node: &SyntaxNode) -> bool {
    node.descendants()
        .filter_map(ast::TypePattern::cast)
        .any(|p| p.name().is_some_and(|n| n.text() != "_"))
}

fn binds(item: Option<&Item>, label: &ast::SwitchLabel) -> bool {
    matches!(item, Some(Item::Pattern(p)) if has_bindings(p.syntax()))
        || label.guard().is_some_and(|g| has_bindings(g.syntax()))
}

/// 语句组确定能正常结束：没有语句，或者只有表达式语句、局部变量声明和空语句。
fn group_completes(case: &ast::SwitchCase) -> bool {
    case.statements().all(|s| {
        matches!(
            s,
            ast::Stmt::ExprStmt(_) | ast::Stmt::LocalVarDecl(_) | ast::Stmt::EmptyStmt(_)
        )
    })
}

pub(crate) fn case_labels(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    if crate::language_level::language_level(db, file).is_some_and(|level| level < 21)
        || crate::view::has_unusual_escape(db, file)
    {
        return;
    }
    for switch in node.descendants() {
        if !matches!(
            switch.kind(),
            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR
        ) {
            continue;
        }
        let Some(block) = switch.children().find_map(ast::SwitchBlock::cast) else {
            continue;
        };
        let cases: Vec<ast::SwitchCase> = block.cases().collect();
        let statement_groups = cases.first().is_some_and(|c| !c.is_arrow());
        for (i, case) in cases.iter().enumerate() {
            let Some(label) = case.label() else {
                continue;
            };
            let items = items(&label);
            label_items(&items, out);
            guard(&label, items.last(), out);
            if !statement_groups {
                continue;
            }
            let first = items.first();
            if i > 0
                && case.statements().next().is_some()
                && group_completes(&cases[i - 1])
                && matches!(first, Some(Item::Pattern(_)))
                && binds(first, &label)
            {
                out.push(error(
                    first.map_or_else(|| label.syntax().text_range(), Item::range),
                    base_db::trs!(
                        "不能从上一个分支落入带绑定变量的模式",
                        "Illegal fall-through to a pattern"
                    ),
                ));
            } else if case.statements().next().is_none()
                && matches!(first, Some(Item::Pattern(_)))
                && binds(first, &label)
                && cases[i + 1..]
                    .iter()
                    .any(|c| c.statements().next().is_some())
            {
                out.push(error(
                    first.map_or_else(|| label.syntax().text_range(), Item::range),
                    base_db::trs!(
                        "不能从带绑定变量的模式落入下一个分支",
                        "Illegal fall-through from a pattern"
                    ),
                ));
            }
        }
    }
}

/// 一个 `case` 里各项的组合（javac 的 `parseCaseLabel` 和 `checkSwitchCaseStructure`）。
fn label_items(items: &[Item], out: &mut Vec<Diagnostic>) {
    // `default` 只能紧跟在 `null` 后面
    for (i, item) in items.iter().enumerate() {
        if let Item::Default(range) = item {
            if i == 0 || !matches!(items[i - 1], Item::Null(_)) {
                out.push(error(
                    *range,
                    base_db::trs!(
                        "这里不能用 `default` 标签",
                        "Default label not allowed here"
                    ),
                ));
                return;
            }
        }
    }
    let combination = || base_db::trs!("不能这样组合 case 标签", "Invalid case label combination");
    match items {
        [Item::Null(_), Item::Default(_), third, ..] => {
            out.push(error(third.range(), combination()));
        }
        [Item::Null(_), second, ..] if !matches!(second, Item::Default(_)) => {
            out.push(error(second.range(), combination()));
        }
        [Item::Const(_), rest @ ..] => {
            if let Some(bad) = rest.iter().find(|i| !matches!(i, Item::Const(_))) {
                out.push(error(bad.range(), combination()));
            }
        }
        [Item::Pattern(_), second, rest @ ..] => {
            let binds = items
                .iter()
                .any(|i| matches!(i, Item::Pattern(p) if has_bindings(p.syntax())));
            if binds {
                out.push(error(
                    second.range(),
                    base_db::trs!(
                        "不能从带绑定变量的模式落入下一个标签",
                        "Illegal fall-through from a pattern"
                    ),
                ));
            }
            if let Some(bad) = std::iter::once(second)
                .chain(rest)
                .find(|i| matches!(i, Item::Const(_) | Item::Null(_)))
            {
                if !binds || bad.range() != second.range() {
                    out.push(error(bad.range(), combination()));
                }
            }
        }
        _ => {}
    }
}

/// 守卫只能跟在模式后面，并且不能是常量 `false`。
fn guard(label: &ast::SwitchLabel, last: Option<&Item>, out: &mut Vec<Diagnostic>) {
    let Some(guard) = label.guard() else { return };
    if !matches!(last, Some(Item::Pattern(_))) {
        out.push(error(
            guard.syntax().text_range(),
            base_db::trs!(
                "只有模式标签才能带守卫",
                "Guards are only allowed for case with a pattern"
            ),
        ));
        return;
    }
    let Some(expr) = guard.expr() else { return };
    if is_false(&expr) {
        out.push(error(
            expr.syntax().text_range(),
            base_db::trs!(
                "守卫是值为 `false` 的常量表达式",
                "This case label has a guard that is a constant expression with value 'false'"
            ),
        ));
    }
}

/// 字面量 `false`、`!true`（可以带括号）。
fn is_false(expr: &ast::Expr) -> bool {
    literal_bool(expr) == Some(false)
}

fn literal_bool(expr: &ast::Expr) -> Option<bool> {
    match expr {
        ast::Expr::ParenExpr(paren) => literal_bool(&paren.expr()?),
        ast::Expr::Literal(literal) => match literal.kind()? {
            SyntaxKind::TRUE_KW => Some(true),
            SyntaxKind::FALSE_KW => Some(false),
            _ => None,
        },
        ast::Expr::UnaryExpr(prefix)
            if prefix.op_token().map(|t| t.kind()) == Some(SyntaxKind::BANG) =>
        {
            literal_bool(&prefix.operand()?).map(|b| !b)
        }
        _ => None,
    }
}
