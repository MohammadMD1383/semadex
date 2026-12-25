//! Java 语法规则。
//!
//! 每个函数对应一条产生式，只通过 `Parser` 的原语操作 token，并保证：
//! - 任何输入都不会 panic，也不会死循环（所有循环都检查"是否前进"）；
//! - 出错时尽量产出形状正常的节点（缺失的部分留空），方便补全等功能在残缺代码上工作。

mod expressions;
mod items;
mod patterns;
mod statements;
mod types;

use crate::{
    parser::Parser,
    SyntaxKind::{self, *},
    T,
};

/// 单独解析一个块。见 [`crate::parse_block`]。
pub(crate) fn block_fragment(p: &mut Parser<'_>) {
    statements::block(p);
}

pub(crate) fn compilation_unit(p: &mut Parser<'_>) {
    let m = p.start();
    while !p.at(EOF) {
        let before = p.pos();
        top_level(p);
        if p.pos() == before {
            p.err_and_bump("此处应为声明");
        }
    }
    m.complete(p, COMPILATION_UNIT);
}

fn top_level(p: &mut Parser<'_>) {
    match p.current() {
        T![;] => {
            p.bump(T![;]);
            return;
        }
        T![import] => {
            import_decl(p);
            return;
        }
        _ => {}
    }

    let m = p.start();
    let has_modifiers = modifiers(p);
    if p.at(T![package]) {
        p.bump(T![package]);
        qualified_name(p);
        p.expect(T![;]);
        m.complete(p, PACKAGE_DECL);
    } else if at_module_decl(p) {
        module_decl_rest(p);
        m.complete(p, MODULE_DECL);
    } else {
        // 类型声明；也接受顶层的方法和字段（紧凑源文件 / 隐式类）
        items::member_rest(p, m, has_modifiers);
    }
}

fn import_decl(p: &mut Parser<'_>) {
    let m = p.start();
    p.bump(T![import]);
    // `import module M;`。`module` 是上下文关键字：`import module.foo.Bar;` 仍是普通导入
    if p.at_contextual(MODULE_KW) && p.nth(1) == IDENT {
        p.bump(MODULE_KW);
        qualified_name(p);
        p.expect(T![;]);
        m.complete(p, IMPORT_DECL);
        return;
    }
    p.eat(T![static]);
    qualified_name(p);
    if p.eat(T![.]) && !p.eat(T![*]) {
        p.error("此处应为标识符或 `*`");
    }
    p.expect(T![;]);
    m.complete(p, IMPORT_DECL);
}

fn at_module_decl(p: &Parser<'_>) -> bool {
    (p.at_contextual(MODULE_KW) && p.nth(1) == IDENT)
        || (p.at_contextual(OPEN_KW) && p.nth_contextual(1, MODULE_KW) && p.nth(2) == IDENT)
}

fn module_decl_rest(p: &mut Parser<'_>) {
    p.eat(OPEN_KW);
    p.bump(MODULE_KW);
    qualified_name(p);
    if !p.at(T!['{']) {
        p.error("此处应为 `{`");
        return;
    }
    let m = p.start();
    p.bump(T!['{']);
    while !p.at(EOF) && !p.at(T!['}']) {
        let before = p.pos();
        module_directive(p);
        if p.pos() == before {
            p.err_and_bump("此处应为模块指令");
        }
    }
    p.expect(T!['}']);
    m.complete(p, MODULE_BODY);
}

fn module_directive(p: &mut Parser<'_>) {
    let m = p.start();
    let kind = if p.at_contextual(REQUIRES_KW) {
        p.bump(REQUIRES_KW);
        // JLS 7.7.1：`transitive` 和 `static` 的顺序随意。模块名本身也可以是
        // `transitive`（`requires transitive;`），所以只在后面还有名字或 `static`
        // 时才把它当修饰符。
        loop {
            if p.at(T![static]) {
                p.bump(T![static]);
            } else if p.at_contextual(TRANSITIVE_KW)
                && (p.nth(1) == IDENT || p.nth(1) == T![static])
            {
                p.bump(TRANSITIVE_KW);
            } else {
                break;
            }
        }
        qualified_name(p);
        REQUIRES_DIRECTIVE
    } else if p.at_contextual(EXPORTS_KW) || p.at_contextual(OPENS_KW) {
        let kind = if p.at_contextual(EXPORTS_KW) {
            p.bump(EXPORTS_KW);
            EXPORTS_DIRECTIVE
        } else {
            p.bump(OPENS_KW);
            OPENS_DIRECTIVE
        };
        qualified_name(p);
        if p.at_contextual(TO_KW) {
            p.bump(TO_KW);
            qualified_name_list(p);
        }
        kind
    } else if p.at_contextual(USES_KW) {
        p.bump(USES_KW);
        qualified_name(p);
        USES_DIRECTIVE
    } else if p.at_contextual(PROVIDES_KW) {
        p.bump(PROVIDES_KW);
        qualified_name(p);
        if p.at_contextual(WITH_KW) {
            p.bump(WITH_KW);
            qualified_name_list(p);
        } else {
            p.error("此处应为 `with`");
        }
        PROVIDES_DIRECTIVE
    } else {
        m.abandon(p);
        return;
    };
    p.expect(T![;]);
    m.complete(p, kind);
}

fn qualified_name_list(p: &mut Parser<'_>) {
    qualified_name(p);
    while p.eat(T![,]) {
        qualified_name(p);
    }
}

/// 吃掉两项之间的逗号，没有逗号时返回 `false`。
///
/// 只有数组初值和枚举常量列表允许末尾有逗号（JLS 10.6、8.9.1），别的列表里逗号后面直接是
/// `close` 就是少了一项：在 `close` 处报 `missing`，和这里缺一项时的其他写法一致。
fn list_comma(p: &mut Parser<'_>, close: SyntaxKind, missing: &str) -> bool {
    if !p.eat(T![,]) {
        return false;
    }
    if p.at(close) {
        p.error(missing);
    }
    true
}

// ---- 名字 ----

fn name(p: &mut Parser<'_>) {
    if p.at(IDENT) {
        let m = p.start();
        p.bump(IDENT);
        m.complete(p, NAME);
    } else {
        p.error("此处应为名字");
    }
}

fn name_ref(p: &mut Parser<'_>) {
    if p.at(IDENT) {
        let m = p.start();
        p.bump(IDENT);
        m.complete(p, NAME_REF);
    } else {
        p.error("此处应为标识符");
    }
}

/// `a.b.c`，左结合地嵌套成 `QUALIFIED_NAME`。不吃结尾的 `.*`。
fn qualified_name(p: &mut Parser<'_>) {
    let m = p.start();
    name_ref(p);
    let mut cm = m.complete(p, QUALIFIED_NAME);
    while p.at(T![.]) && p.nth(1) == IDENT {
        let m = cm.precede(p);
        p.bump(T![.]);
        name_ref(p);
        cm = m.complete(p, QUALIFIED_NAME);
    }
}

// ---- 修饰符与注解 ----

/// 解析修饰符和注解，至少有一个时产出 `MODIFIER_LIST` 并返回 `true`。
fn modifiers(p: &mut Parser<'_>) -> bool {
    let m = p.start();
    let mut any = false;
    loop {
        match p.current() {
            T![@] if p.nth(1) != T![interface] => annotation(p),
            PUBLIC_KW | PROTECTED_KW | PRIVATE_KW | STATIC_KW | ABSTRACT_KW | FINAL_KW
            | NATIVE_KW | TRANSIENT_KW | VOLATILE_KW | STRICTFP_KW => p.bump_any(),
            // `synchronized (lock) {}` 是语句，不是修饰符
            SYNCHRONIZED_KW if p.nth(1) != T!['('] => p.bump_any(),
            // `default:` / `default ->` 是 switch 标签
            DEFAULT_KW if p.nth(1) != T![:] && p.nth(1) != T![->] => p.bump_any(),
            IDENT if p.at(NON_SEALED_KW) => p.bump(NON_SEALED_KW),
            IDENT
                if p.at_contextual(SEALED_KW)
                    && (can_follow_sealed(p.nth(1)) || p.nth_at(1, NON_SEALED_KW)) =>
            {
                p.bump(SEALED_KW)
            }
            _ => break,
        }
        any = true;
    }
    if any {
        m.complete(p, MODIFIER_LIST);
    } else {
        m.abandon(p);
    }
    any
}

fn can_follow_sealed(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        CLASS_KW
            | INTERFACE_KW
            | ABSTRACT_KW
            | PUBLIC_KW
            | PROTECTED_KW
            | PRIVATE_KW
            | STATIC_KW
            | FINAL_KW
            | STRICTFP_KW
            | AT
    )
}

fn annotation(p: &mut Parser<'_>) {
    let m = p.start();
    p.bump(T![@]);
    qualified_name(p);
    if p.at(T!['(']) {
        let args = p.start();
        p.bump(T!['(']);
        let mut before = p.pos();
        while !p.at(EOF) && !p.at(T![')']) {
            before = p.pos();
            annotation_arg(p);
            if !list_comma(p, T![')'], "此处应为表达式") || p.pos() == before {
                break;
            }
        }
        rest_of_values(p, T![')'], annotation_arg, p.pos() == before);
        p.expect(T![')']);
        args.complete(p, ANNOTATION_ARG_LIST);
    }
    m.complete(p, ANNOTATION);
}

/// 注解实参：`值` 或 `名字 = 值`。
fn annotation_arg(p: &mut Parser<'_>) {
    let m = p.start();
    if p.at(IDENT) && p.nth(1) == T![=] {
        name_ref(p);
        p.bump(T![=]);
    }
    element_value(p);
    m.complete(p, ANNOTATION_ARG);
}

/// 注解元素值：嵌套注解、`{...}` 数组或条件表达式。
fn element_value(p: &mut Parser<'_>) {
    match p.current() {
        T![@] => annotation(p),
        T!['{'] => {
            let m = p.start();
            p.bump(T!['{']);
            let mut before = p.pos();
            while !p.at(EOF) && !p.at(T!['}']) {
                before = p.pos();
                element_value(p);
                if !p.eat(T![,]) || p.pos() == before {
                    break;
                }
            }
            rest_of_values(p, T!['}'], element_value, p.pos() == before);
            p.expect(T!['}']);
            m.complete(p, ARRAY_INITIALIZER);
        }
        _ => {
            expressions::conditional_expr(p, true);
        }
    }
}

/// 注解的值列表因为语法错误（少逗号、多了 `[` 等）提前结束时，把自己的右括号之前剩下的内容
/// 留在列表里：能当值的照常解析，其余的包进 `ERROR`。
///
/// `reported`：列表就是因为当前 token 不是值而停下的，已经报过错。
/// 右括号还没写时什么都不做：后面的成员、参数不能被当成注解的值。
fn rest_of_values(
    p: &mut Parser<'_>,
    close: SyntaxKind,
    value: fn(&mut Parser<'_>),
    mut reported: bool,
) {
    let slot = usize::from(close == T!['}']);
    if p.unclosed_at[slot] == Some(p.pos()) {
        return;
    }
    let Some(len) = list_close(p, close) else {
        p.unclosed_at[slot] = Some(p.pos());
        return;
    };
    let end = p.pos() + len;
    let at_value = |p: &Parser<'_>| {
        expressions::starts_unary_not_plus_minus(p.current())
            || matches!(
                p.current(),
                AT | L_CURLY | PLUS | MINUS | PLUS_PLUS | MINUS_MINUS
            )
    };
    let mut separated = false;
    while p.pos() < end {
        if p.eat(T![,]) {
            separated = true;
        } else if at_value(p) {
            if !separated {
                p.error("此处应为 `,`");
            }
            value(p);
            separated = false;
        } else {
            let m = p.start();
            if !reported {
                p.error("此处应为表达式");
            }
            while p.pos() < end && !p.at(T![,]) && !at_value(p) {
                p.bump_any();
            }
            m.complete(p, ERROR);
            separated = true;
        }
        reported = false;
    }
}

/// [`list_close`] 最多看多少个 token：残缺的文件里可能有很多没写完的注解，每个都会往后找。
const LIST_CLOSE_LOOKAHEAD: usize = 2000;

/// 注解的值列表在当前位置出错之后，自己的右括号是第几个前瞻 token。
/// 先遇到像是声明的内容，或者右括号更像是外层的，都算没有。
fn list_close(p: &Parser<'_>, close: SyntaxKind) -> Option<usize> {
    // `f(@A(1 String s)`：圆括号里除了这些，后面的内容更可能是参数
    if close == T![')']
        && !p.current().is_literal()
        && !(p.at(IDENT) && p.nth(1) == T![=])
        && !matches!(p.current(), L_BRACK | R_BRACK | COLON | EQ | ERROR_TOKEN)
    {
        return None;
    }
    // 这些 token 前面的右圆括号属于参数表、方法调用等，不是注解的
    let after_outer_paren = |kind| {
        matches!(
            kind,
            L_CURLY | ARROW | THROWS_KW | IMPLEMENTS_KW | SEMICOLON
        )
    };
    let (mut parens, mut braces) = (0usize, 0usize);
    let mut declares = false;
    let mut prev = EOF;
    for i in 0..LIST_CLOSE_LOOKAHEAD {
        let kind = p.nth(i);
        let next = p.nth(i + 1);
        match kind {
            EOF | SEMICOLON | THROWS_KW | INTERFACE_KW | ENUM_KW => return None,
            // `Foo.class`、`void.class` 是值
            CLASS_KW if prev != DOT => return None,
            VOID_KW if next != DOT => return None,
            _ if kind.is_modifier_keyword() => return None,
            // 方法体、类体。这里放行的前一个 token 要和 `Parse::reparse` 里的一致
            L_CURLY if !matches!(prev, COMMA | EQ | L_PAREN | L_CURLY) => return None,
            IDENT if prev.is_primitive_type_keyword() => return None,
            // `类型 名字`。只看这个不够：`{METHOD FIELD}` 只是少了逗号
            IDENT if parens + braces == 0 && matches!(prev, IDENT | GT | R_BRACK) => {
                if next == T![:] || close == T!['}'] && matches!(next, L_PAREN | EQ) {
                    return None;
                }
                declares |= next != T![=];
            }
            L_PAREN => parens += 1,
            R_PAREN if parens > 0 => parens -= 1,
            R_PAREN => {
                // `int f(String @A(1 [] a) []`、`… a) @B []`：方法的数组维度。注解的圆括号不能配对着跳过：
                // 会看过所在块的花括号，`Parse::reparse` 就不能只重做那个块
                let own = close == T![')']
                    && braces == 0
                    && !after_outer_paren(next)
                    && !(declares
                        && (next == T!['[']
                            || next == AT && p.nth(i + 2) == IDENT && p.nth(i + 3) == T!['[']));
                return own.then_some(i);
            }
            L_CURLY => braces += 1,
            R_CURLY if braces > 0 => braces -= 1,
            R_CURLY => {
                // 数组后面必须还是注解的内容，否则这是外层类体、枚举体的右花括号
                let own = match next {
                    R_PAREN => !after_outer_paren(p.nth(i + 2)),
                    COMMA => p.nth(i + 2) == IDENT && p.nth(i + 3) == T![=],
                    _ => false,
                };
                return (own && close == T!['}'] && parens == 0).then_some(i);
            }
            _ => {}
        }
        prev = kind;
    }
    None
}
