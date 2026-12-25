//! 不看 `final` 就能断定变量不是常量变量（JLS §4.12.4）的证据。`final` 可以是隐含的（接口字段、
//! Lombok 的 `val` 和 `@FieldDefaults`、`lombok.config`），声明里没写不能当证据。

use base_db::Db;
use hir_def::{class_source_file, lower_type, FieldId, TypeRef};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{body_syntax, field_data, field_ty, BodyId, Ty};

/// 只有基本类型和 `String` 的变量可以是常量变量。看声明里写的类型：`String` 可能解析到别的局部类，用解析
/// 结果会把常量变量当成不是。解析不出来的也不算，那可能是写法没有读对。
fn never_constant_type(written: &TypeRef, resolved: &Ty) -> bool {
    let may_be_constant = match written {
        TypeRef::Primitive(_) | TypeRef::Error => true,
        // `var` 和 Lombok 的 `val` 要推断
        TypeRef::Path(segments) => segments
            .last()
            .is_some_and(|s| matches!(s.name.as_str(), "String" | "var" | "val")),
        TypeRef::Class { name, .. } => name == "java/lang/String",
        _ => false,
    };
    !may_be_constant && !resolved.is_unknown()
}

pub(crate) fn field_never_constant(db: &dyn Db, field: FieldId) -> bool {
    field_never_constant_tracked(db, base_db::workspace(db), field)
}

// 别的文件只依赖这个结论，字段所在文件的其它编辑不会让它们失效
#[salsa::tracked]
fn field_never_constant_tracked(db: &dyn Db, _ws: base_db::Workspace, field: FieldId) -> bool {
    let Some(f) = field_data(db, field) else {
        return false;
    };
    if f.is_enum_constant() || f.constant.is_some() {
        return false;
    }
    if never_constant_type(&f.ty, &field_ty(db, field)) {
        return true;
    }
    match body_syntax(db, BodyId::Field(field)) {
        Some((_, node)) => ast::VariableDeclarator::cast(node)
            .is_none_or(|declarator| initializer_never_constant(&declarator)),
        // class 文件里的常量变量都有 `ConstantValue`
        None => class_source_file(db, field.class).is_none(),
    }
}

/// `ty` 是变量的类型。
pub(crate) fn local_never_constant(declarator: &ast::VariableDeclarator, ty: &Ty) -> bool {
    let written = declarator
        .syntax()
        .parent()
        .and_then(|decl| decl.children().find_map(ast::Type::cast))
        .map_or(TypeRef::Error, |ty| lower_type(&ty))
        .array_of(declarator.extra_dims());
    never_constant_type(&written, ty) || initializer_never_constant(declarator)
}

/// 没有初值，或者初值里有不可能出现在常量表达式里的写法。
fn initializer_never_constant(declarator: &ast::VariableDeclarator) -> bool {
    let Some(initializer) = declarator.initializer() else {
        return true;
    };
    // 类型注解的参数（`(@A({1, 2}) int) 1`）不参与求值
    let in_annotation = |node: &SyntaxNode| {
        node.ancestors()
            .take_while(|n| n != initializer.syntax())
            .any(|n| n.kind() == SyntaxKind::ANNOTATION)
    };
    initializer.syntax().descendants().any(|node| {
        let never = match node.kind() {
            SyntaxKind::LITERAL => node.text() == "null",
            kind => never_in_constant(kind),
        };
        never && !in_annotation(&node)
    })
}

/// 不可能出现在常量表达式（JLS §15.29）里的写法。
pub fn never_in_constant(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::METHOD_CALL
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::ARRAY_ACCESS
            | SyntaxKind::ARRAY_INITIALIZER
            | SyntaxKind::ARRAY_CREATION_EXPR
            | SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::METHOD_REF
            | SyntaxKind::ASSIGN_EXPR
            | SyntaxKind::POSTFIX_EXPR
            | SyntaxKind::INSTANCEOF_EXPR
            | SyntaxKind::THIS_EXPR
            | SyntaxKind::SWITCH_EXPR
    )
}
