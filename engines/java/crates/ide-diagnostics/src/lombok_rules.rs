//! Lombok 注解的用法错误：不支持的声明目标、互相冲突的参数、非法的 `val` 初值。
//!
//! 只按解析出的注解类型判断（类型来自 `lombok` 包），同名的用户注解不算。只报 Lombok
//! 1.18 自己会拒绝的写法；合法的组合（记录上的 `@Builder` / `@With`、单独的
//! `@Singular` / `@Builder.Default` / `@ToString` 参数、`@UtilityClass` 的静态成员、
//! 能推断出类型的 `val`）保持干净。

use base_db::{Db, SourceFile};
use hir::{class_header, Semantics, TypeNs};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

/// 识别出的 Lombok 注解。只列出要检查的，其余 Lombok 注解也认出来（`Other`），
/// 用来和同名的用户注解区分。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lombok {
    Data,
    Value,
    Getter,
    Setter,
    ToString,
    EqualsAndHashCode,
    BuilderDefault,
    Singular,
    UtilityClass,
    ToStringExclude,
    ToStringInclude,
    Other,
}

struct Ann {
    node: ast::Annotation,
    kind: Lombok,
}

/// 注解所在的声明种类（注解必须直接写在声明的修饰符列表里）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclKind {
    Class,
    Enum,
    Record,
    Interface,
    Annotation,
    Field,
    Other,
}

fn error(range: TextRange, message: String) -> Diagnostic {
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code: DiagnosticCode::InvalidLombok,
        unused: false,
    }
}

fn classify(binary_name: &str) -> Option<Lombok> {
    if !binary_name.starts_with("lombok/") {
        return None;
    }
    Some(match binary_name {
        "lombok/Data" => Lombok::Data,
        "lombok/Value" => Lombok::Value,
        "lombok/Getter" => Lombok::Getter,
        "lombok/Setter" => Lombok::Setter,
        "lombok/ToString" => Lombok::ToString,
        "lombok/EqualsAndHashCode" => Lombok::EqualsAndHashCode,
        "lombok/Builder$Default" => Lombok::BuilderDefault,
        "lombok/Singular" => Lombok::Singular,
        "lombok/experimental/UtilityClass" => Lombok::UtilityClass,
        "lombok/ToString$Exclude" => Lombok::ToStringExclude,
        "lombok/ToString$Include" => Lombok::ToStringInclude,
        _ => Lombok::Other,
    })
}

fn lombok_of(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    annotation: &ast::Annotation,
) -> Option<Lombok> {
    let name = annotation.name()?;
    let scope = sema.type_scope(file, annotation.syntax());
    let TypeNs::Class(class) = hir::resolve_type_path(db, &scope, &name.segments())? else {
        return None;
    };
    let header = class_header(db, class)?;
    classify(&header.binary_name)
}

fn annotation_name_range(annotation: &ast::Annotation) -> TextRange {
    annotation
        .name()
        .map(|name| name.syntax().text_range())
        .unwrap_or_else(|| annotation.syntax().text_range())
}

/// 注解所在修饰符列表的主人（声明节点）。
fn modifier_owner(annotation: &ast::Annotation) -> Option<SyntaxNode> {
    annotation
        .syntax()
        .parent()
        .filter(|p| p.kind() == SyntaxKind::MODIFIER_LIST)?
        .parent()
}

fn declaration_kind(annotation: &ast::Annotation) -> DeclKind {
    let Some(owner) = modifier_owner(annotation) else {
        return DeclKind::Other;
    };
    match owner.kind() {
        SyntaxKind::CLASS_DECL => DeclKind::Class,
        SyntaxKind::ENUM_DECL => DeclKind::Enum,
        SyntaxKind::RECORD_DECL => DeclKind::Record,
        SyntaxKind::INTERFACE_DECL => DeclKind::Interface,
        SyntaxKind::ANNOTATION_TYPE_DECL => DeclKind::Annotation,
        SyntaxKind::FIELD_DECL => DeclKind::Field,
        _ => DeclKind::Other,
    }
}

fn is_type_decl(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::CLASS_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ANNOTATION_TYPE_DECL
    )
}

/// 注解用在了 Lombok 不支持的目标上（Lombok 的 "only supported on ..." 错误）。
fn target_diagnostics(annotations: &[Ann], out: &mut Vec<Diagnostic>) {
    for ann in annotations {
        let decl = declaration_kind(&ann.node);
        // 类型位置上的注解由 `@Target` 检查负责，这里只看声明
        if decl == DeclKind::Other {
            continue;
        }
        // 只能写在类型上的注解写在字段上时，javac 报的是 `@Target` 不适用，
        // Lombok 的处理不会运行，不要再报一条
        let type_level = matches!(
            ann.kind,
            Lombok::Data
                | Lombok::Value
                | Lombok::ToString
                | Lombok::EqualsAndHashCode
                | Lombok::UtilityClass
        );
        if type_level && decl == DeclKind::Field {
            continue;
        }
        let message = match ann.kind {
            Lombok::Data if decl != DeclKind::Class => base_db::trs!(
                "`@Data` 只能用在类上",
                "@Data is only supported on a class."
            ),
            Lombok::Value if decl != DeclKind::Class => base_db::trs!(
                "`@Value` 只能用在类上",
                "@Value is only supported on a class."
            ),
            Lombok::Getter
                if !matches!(decl, DeclKind::Class | DeclKind::Enum | DeclKind::Field) =>
            {
                base_db::trs!(
                    "`@Getter` 只能用在类、枚举或字段上",
                    "@Getter is only supported on a class, an enum, or a field."
                )
            }
            Lombok::Setter if !matches!(decl, DeclKind::Class | DeclKind::Field) => {
                base_db::trs!(
                    "`@Setter` 只能用在类或字段上",
                    "@Setter is only supported on a class or a field."
                )
            }
            Lombok::ToString if !matches!(decl, DeclKind::Class | DeclKind::Enum) => {
                base_db::trs!(
                    "`@ToString` 只能用在类或枚举上",
                    "@ToString is only supported on a class or enum."
                )
            }
            Lombok::EqualsAndHashCode if decl != DeclKind::Class => base_db::trs!(
                "`@EqualsAndHashCode` 只能用在类上",
                "@EqualsAndHashCode is only supported on a class."
            ),
            Lombok::UtilityClass if decl != DeclKind::Class => base_db::trs!(
                "`@UtilityClass` 只能用在类上",
                "@UtilityClass is only supported on a class."
            ),
            _ => continue,
        };
        out.push(error(annotation_name_range(&ann.node), message.to_owned()));
    }
}

/// `@ToString` 的旧式 `exclude` / `of` 参数非空时，类里不能再有 `@ToString.Include` /
/// `@ToString.Exclude`（Lombok 的两套写法不能混用）。
fn old_style_parameter(annotation: &ast::Annotation) -> bool {
    let Some(args) = annotation.arg_list() else {
        return false;
    };
    args.args().any(|arg| {
        let named = arg
            .name_ref()
            .is_some_and(|name| matches!(name.text().as_str(), "exclude" | "of"));
        named
            && arg
                .value_expr()
                .is_some_and(|expr| array_non_empty(&expr) == Some(true))
    })
}

/// 数组实参是不是非空：字符串字面量（单个元素可以不写花括号）和数组初始化式能判断，
/// 常量之类的表达式判断不了（`None`，不报）。
fn array_non_empty(expr: &ast::Expr) -> Option<bool> {
    match expr {
        ast::Expr::Literal(lit) if lit.kind() == Some(SyntaxKind::STRING_LITERAL) => Some(true),
        ast::Expr::ArrayInitializer(array) => Some(array.exprs().next().is_some()),
        _ => None,
    }
}

/// 互相冲突的 Lombok 选项。
fn conflict_diagnostics(annotations: &[Ann], out: &mut Vec<Diagnostic>) {
    for ann in annotations {
        match ann.kind {
            // 同一个字段上 @Singular 和 @Builder.Default 不能共存
            Lombok::BuilderDefault => {
                let owner = modifier_owner(&ann.node);
                let singular = annotations.iter().any(|other| {
                    other.kind == Lombok::Singular && modifier_owner(&other.node) == owner
                });
                if singular {
                    out.push(error(
                        annotation_name_range(&ann.node),
                        base_db::trs!(
                            "`@Builder.Default` 和 `@Singular` 不能同时使用",
                            "@Builder.Default and @Singular cannot be mixed."
                        )
                        .to_owned(),
                    ));
                }
            }
            // 类上的 @ToString(exclude/of = ...) 和成员上的 @ToString.Include/Exclude 不能共存
            Lombok::ToString => {
                let Some(owner) = modifier_owner(&ann.node).filter(|o| is_type_decl(o.kind()))
                else {
                    continue;
                };
                if !old_style_parameter(&ann.node) {
                    continue;
                }
                let marked = annotations.iter().any(|other| {
                    if !matches!(
                        other.kind,
                        Lombok::ToStringExclude | Lombok::ToStringInclude
                    ) {
                        return false;
                    }
                    let Some(member) = modifier_owner(&other.node) else {
                        return false;
                    };
                    if !matches!(
                        member.kind(),
                        SyntaxKind::FIELD_DECL | SyntaxKind::METHOD_DECL
                    ) {
                        return false;
                    }
                    member
                        .ancestors()
                        .find(|node| is_type_decl(node.kind()))
                        .is_some_and(|decl| decl == owner)
                });
                if marked {
                    out.push(error(
                        annotation_name_range(&ann.node),
                        base_db::trs!(
                            "旧的 `exclude`/`of` 参数不能和新的 `@Include`/`@Exclude` 注解一起使用",
                            "The old-style 'exclude/of' parameter cannot be used together with the new-style @Include / @Exclude annotations."
                        )
                        .to_owned(),
                    ));
                }
            }
            _ => {}
        }
    }
}

/// `val` 的声明类型：解析出来是 `lombok.val`（类或注解都行）。
fn is_val_type(db: &dyn Db, sema: &Semantics<'_>, file: SourceFile, ty: &ast::Type) -> bool {
    let ast::Type::ClassType(class) = ty else {
        return false;
    };
    let scope = sema.type_scope(file, ty.syntax());
    match hir::resolve_type_path(db, &scope, &class.segments()) {
        Some(TypeNs::Class(class)) => &*class.binary_name(db) == "lombok/val",
        _ => false,
    }
}

fn strip_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::ParenExpr(paren) = &expr {
        let Some(inner) = paren.expr() else {
            break;
        };
        expr = inner;
    }
    expr
}

/// `val` 局部变量必须能从初值推断类型：要有初值，初值不能是 `null` 或 lambda。
fn val_diagnostics(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    root: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    for decl in root.descendants().filter_map(ast::LocalVarDecl::cast) {
        let Some(ty) = decl.ty() else {
            continue;
        };
        if !is_val_type(db, sema, file, &ty) {
            continue;
        }
        for declarator in decl.declarators() {
            let Some(name) = declarator.name() else {
                continue;
            };
            let name_text = name.text();
            let range = name.syntax().text_range();
            let Some(initializer) = declarator.initializer() else {
                out.push(error(
                    range,
                    base_db::tr!(
                        "局部变量上的 `val` 需要初始化表达式",
                        "'val' on a local variable requires an initializer expression"
                    ),
                ));
                continue;
            };
            match strip_parens(initializer) {
                ast::Expr::Literal(lit) if lit.kind() == Some(SyntaxKind::NULL_KW) => {
                    out.push(error(
                        range,
                        base_db::tr!(
                            "无法推断局部变量 `{name_text}` 的类型（初始化式是 `null`）",
                            "cannot infer type for local variable `{name_text}` (variable initializer is 'null')"
                        ),
                    ));
                }
                ast::Expr::LambdaExpr(_) => {
                    out.push(error(
                        range,
                        base_db::tr!(
                            "无法推断局部变量 `{name_text}` 的类型（lambda 表达式需要显式的目标类型）",
                            "cannot infer type for local variable `{name_text}` (lambda expression needs an explicit target-type)"
                        ),
                    ));
                }
                _ => {}
            }
        }
    }
}

/// `@UtilityClass` 的类不能自己声明构造器（Lombok 会生成私有的无参构造器）。
fn utility_class_diagnostics(annotations: &[Ann], root: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let utilities: Vec<SyntaxNode> = annotations
        .iter()
        .filter(|ann| ann.kind == Lombok::UtilityClass)
        .filter_map(|ann| modifier_owner(&ann.node))
        .filter(|owner| owner.kind() == SyntaxKind::CLASS_DECL)
        .collect();
    if utilities.is_empty() {
        return;
    }
    for ctor in root.descendants().filter_map(ast::ConstructorDecl::cast) {
        let Some(owner) = ctor
            .syntax()
            .ancestors()
            .find(|node| is_type_decl(node.kind()))
        else {
            continue;
        };
        if !utilities.contains(&owner) {
            continue;
        }
        let range = ctor
            .name()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| ctor.syntax().text_range());
        out.push(error(
            range,
            base_db::trs!(
                "`@UtilityClass` 的类不能声明构造器",
                "@UtilityClasses cannot have declared constructors."
            )
            .to_owned(),
        ));
    }
}

pub(crate) fn lombok_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    let text = file.text(db);
    // Lombok 的注解和 `val` 都要 import 或写全限定名，文件里一定有 "lombok"
    if !text.contains("lombok") {
        return;
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let annotations: Vec<Ann> = root
        .descendants()
        .filter_map(ast::Annotation::cast)
        .filter_map(|node| {
            let kind = lombok_of(db, &sema, file, &node)?;
            Some(Ann { node, kind })
        })
        .collect();
    target_diagnostics(&annotations, out);
    conflict_diagnostics(&annotations, out);
    val_diagnostics(db, &sema, file, &root, out);
    utility_class_diagnostics(&annotations, &root, out);
}
