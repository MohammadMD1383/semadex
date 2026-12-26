//! 集合的内容只写不读 / 只读不写（局部变量）：
//!
//! - 往集合里添加、删除，却从来不读它的内容：这些修改都白做了；
//! - 用一个新建的空集合，却从来不往里加东西：查询的结果永远是空的。
//!
//! 只看初值是新建集合（`new ArrayList<>(…)`）的变量。每次使用按方法名归类；集合被当作实参
//! 传出去、被返回、被赋给别的变量、被重新赋值、在匿名类 / 局部类里用到，或者调用了不认识的
//! 方法时，就当作"逃逸"，不再判断。

use base_db::Db;
use hir::{InferenceResult, LocalKind, Resolution, Ty};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

const UPDATES: &[&str] = &[
    "add",
    "addAll",
    "addFirst",
    "addLast",
    "put",
    "putAll",
    "putIfAbsent",
    "removeAll",
    "removeIf",
    "retainAll",
    "clear",
    "set",
    "offer",
    "offerFirst",
    "offerLast",
    "push",
    "compute",
    "computeIfAbsent",
    "computeIfPresent",
    "merge",
    "replaceAll",
    "sort",
];

const QUERIES: &[&str] = &[
    "get",
    "getOrDefault",
    "contains",
    "containsAll",
    "containsKey",
    "containsValue",
    "size",
    "isEmpty",
    "iterator",
    "listIterator",
    "stream",
    "parallelStream",
    "forEach",
    "toArray",
    "indexOf",
    "lastIndexOf",
    "getFirst",
    "getLast",
    "peek",
    "peekFirst",
    "peekLast",
    "element",
    "first",
    "last",
    "equals",
    "hashCode",
    "toString",
];

#[derive(Default)]
struct Usage {
    updated: bool,
    queried: bool,
    escaped: bool,
}

fn is_collection(db: &dyn Db, platform: hir::Platform, ty: &Ty) -> bool {
    ["java/util/Collection", "java/util/Map"]
        .iter()
        .any(|name| {
            hir::lookup_class(db, platform, name)
                .is_some_and(|c| hir::find_super(db, platform, ty, c).is_some())
        })
}

/// 初值是新建的空集合（`new ArrayList<>()`、`new HashMap<>(16)`）。
fn fresh_empty(db: &dyn Db, result: &InferenceResult, init: &ast::Expr) -> bool {
    let ast::Expr::NewExpr(new) = init else {
        return false;
    };
    if new
        .syntax()
        .children()
        .any(|c| c.kind() == SyntaxKind::CLASS_BODY)
    {
        return false;
    }
    // semadex: a number given to a class of the project may fill it: `new RangeSet(5, 0)`.
    let of_the_library = result
        .type_of(new.syntax().text_range())
        .and_then(Ty::as_class)
        .and_then(|it| hir::class_header(db, it))
        .is_some_and(|it| it.binary_name.starts_with("java/util/"));
    if !of_the_library {
        return false;
    }
    let Some(args) = new.arg_list() else {
        return false;
    };
    args.args().all(|a| {
        matches!(
            result.type_of(a.syntax().text_range()),
            Some(Ty::Primitive(_))
        )
    })
}

fn classify(expr: &SyntaxNode, usage: &mut Usage) {
    let Some(parent) = expr.parent() else {
        usage.escaped = true;
        return;
    };
    match parent.kind() {
        SyntaxKind::METHOD_CALL => {
            let Some(call) = ast::MethodCall::cast(parent.clone()) else {
                return;
            };
            let is_receiver = call.receiver().map(|r| r.syntax().clone()).as_ref() == Some(expr);
            if !is_receiver {
                usage.escaped = true;
                return;
            }
            let name = call
                .name_ref()
                .map(|n| n.text().to_string())
                .unwrap_or_default();
            // `remove` 的返回值有用时也算读
            let value_used = parent
                .parent()
                .is_none_or(|p| p.kind() != SyntaxKind::EXPR_STMT);
            if name == "remove" {
                usage.updated = true;
                usage.queried |= value_used;
            } else if UPDATES.contains(&name.as_str()) {
                usage.updated = true;
                // 返回值（`if (seen.add(x))`、`put` 返回的旧值）被用到也是一种读
                usage.queried |= value_used;
            } else if QUERIES.contains(&name.as_str()) {
                usage.queried = true;
            } else {
                usage.escaped = true;
            }
        }
        // `for (x : list)`
        SyntaxKind::FOREACH_STMT => {
            let is_iterable = ast::ForeachStmt::cast(parent)
                .and_then(|f| f.iterable())
                .is_some_and(|i| i.syntax() == expr);
            if is_iterable {
                usage.queried = true;
            } else {
                usage.escaped = true;
            }
        }
        // `list == null` / `list != null` 不涉及内容
        SyntaxKind::BINARY_EXPR
            if ast::BinaryExpr::cast(parent.clone()).is_some_and(|b| {
                matches!(b.op_kind(), Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ))
            }) => {}
        _ => usage.escaped = true,
    }
}

fn check_body(
    db: &dyn Db,
    platform: hir::Platform,
    result: &InferenceResult,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    for (index, local) in result.locals().iter().enumerate() {
        if local.kind != LocalKind::Local || !is_collection(db, platform, &local.ty) {
            continue;
        }
        let Some(name) = node
            .covering_element(local.decl_range)
            .into_node()
            .and_then(ast::Name::cast)
            .or_else(|| {
                node.covering_element(local.decl_range)
                    .parent()
                    .and_then(ast::Name::cast)
            })
        else {
            continue;
        };
        let Some(declarator) = name
            .syntax()
            .parent()
            .and_then(ast::VariableDeclarator::cast)
        else {
            continue;
        };
        if declarator
            .syntax()
            .parent()
            .is_none_or(|p| p.kind() != SyntaxKind::LOCAL_VAR_DECL)
        {
            continue;
        }
        let text = name.text().to_string();
        // 匿名类 / 局部类里的使用不在这个体里，看不到
        if node
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::CLASS_BODY)
            .any(|b| b.text().to_string().contains(&text))
        {
            continue;
        }
        let mut usage = Usage::default();
        // 初值必须是新建的集合：从别处拿来的集合，修改在别处看得到
        let Some(ast::Expr::NewExpr(new)) = declarator.initializer() else {
            continue;
        };
        if new
            .syntax()
            .children()
            .any(|c| c.kind() == SyntaxKind::CLASS_BODY)
        {
            continue;
        }
        let fresh = fresh_empty(db, result, &ast::Expr::NewExpr(new));
        let mut uses = 0;
        for expr in node.descendants().filter_map(ast::NameExpr::cast) {
            let Some(name_ref) = expr.name_ref() else {
                continue;
            };
            if name_ref.text() != text.as_str() {
                continue;
            }
            let Some(Resolution::Local(id)) = result.resolution(name_ref.syntax().text_range())
            else {
                continue;
            };
            if *id as usize != index {
                continue;
            }
            uses += 1;
            classify(expr.syntax(), &mut usage);
            if usage.escaped {
                break;
            }
        }
        if usage.escaped || uses == 0 {
            continue;
        }
        let message = if usage.updated && !usage.queried {
            base_db::tr!(
                "集合 `{text}` 的内容只被修改，从来没有被读取",
                "Contents of collection `{text}` are updated, but never queried"
            )
        } else if usage.queried && !usage.updated && fresh {
            base_db::tr!(
                "集合 `{text}` 从来没有添加过内容，查询的结果总是空的",
                "Contents of collection `{text}` are queried, but never updated"
            )
        } else {
            continue;
        };
        out.push(Diagnostic {
            range: name.syntax().text_range(),
            message,
            severity: Severity::Warning,
            code: DiagnosticCode::MismatchedCollection,
            unused: false,
        });
    }
}

/// semadex: calls that change a `StringBuilder` and give it back.
const BUILDER_UPDATES: &[&str] = &[
    "append",
    "appendCodePoint",
    "delete",
    "deleteCharAt",
    "ensureCapacity",
    "insert",
    "repeat",
    "replace",
    "reverse",
    "setCharAt",
    "setLength",
    "trimToSize",
];

/// semadex: whether the use of a new array or builder only fills it.
fn only_fills(expr: &SyntaxNode, is_array: bool) -> bool {
    let is_statement = |it: &SyntaxNode| {
        it.parent()
            .is_some_and(|it| it.kind() == SyntaxKind::EXPR_STMT)
    };
    if is_array {
        // `values[i] = x;`
        let Some(access) = expr.parent().and_then(ast::ArrayAccess::cast) else {
            return false;
        };
        let Some(assign) = access.syntax().parent().and_then(ast::AssignExpr::cast) else {
            return false;
        };
        return access.array().is_some_and(|it| it.syntax() == expr)
            && assign
                .lhs()
                .is_some_and(|it| it.syntax() == access.syntax())
            && is_statement(assign.syntax());
    }
    // `text.append(a).append(b);`
    let mut at = expr.clone();
    loop {
        let Some(call) = at.parent().and_then(ast::MethodCall::cast) else {
            return at != *expr && is_statement(&at);
        };
        let updates = call.receiver().is_some_and(|it| *it.syntax() == at)
            && call
                .name_ref()
                .is_some_and(|it| BUILDER_UPDATES.contains(&it.text().as_str()));
        if !updates {
            return false;
        }
        at = call.syntax().clone();
    }
}

/// semadex: a `StringBuilder` that gets text nobody reads, and an array that
/// gets values nobody reads.
fn check_filled(
    result: &InferenceResult,
    db: &dyn Db,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    for declarator in node.descendants().filter_map(ast::VariableDeclarator::cast) {
        let Some(decl) = declarator
            .syntax()
            .parent()
            .filter(|it| it.kind() == SyntaxKind::LOCAL_VAR_DECL)
        else {
            continue;
        };
        let (Some(made), Some(name), Some(scope)) =
            (declarator.initializer(), declarator.name(), decl.parent())
        else {
            continue;
        };
        let is_array = match &made {
            // With values in it the array may be a constant to look at.
            ast::Expr::ArrayCreationExpr(it) => {
                if it.initializer().is_some() {
                    continue;
                }
                true
            }
            ast::Expr::NewExpr(it) => {
                let is_builder = result
                    .type_of(it.syntax().text_range())
                    .and_then(Ty::as_class)
                    .and_then(|it| hir::class_header(db, it))
                    .is_some_and(|it| {
                        matches!(
                            &*it.binary_name,
                            "java/lang/StringBuilder" | "java/lang/StringBuffer"
                        )
                    });
                if !is_builder {
                    continue;
                }
                false
            }
            _ => continue,
        };
        let text = name.text();
        let mut uses = 0;
        let fills = scope
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .filter(|it| {
                it.kind() == SyntaxKind::IDENT
                    && it.text() == text
                    && !name.syntax().text_range().contains_range(it.text_range())
            })
            .all(|it| {
                uses += 1;
                it.parent()
                    .and_then(|it| it.parent())
                    .filter(|it| it.kind() == SyntaxKind::NAME_EXPR)
                    .is_some_and(|it| only_fills(&it, is_array))
            });
        if !fills || uses == 0 {
            continue;
        }
        out.push(Diagnostic {
            range: name.syntax().text_range(),
            message: if is_array {
                format!("Values are written to the array `{text}`, but never read")
            } else {
                format!("Text is added to `{text}`, but never read")
            },
            severity: Severity::Warning,
            code: DiagnosticCode::MismatchedCollection,
            unused: false,
        });
    }
}

pub(crate) fn mismatched_collections(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for body in &view.bodies {
        let result = body.result(view);
        if !result.locals().iter().any(|l| l.kind == LocalKind::Local) {
            continue;
        }
        check_filled(&result, view.db, &body.node, out);
        check_body(view.db, view.platform, &result, &body.node, out);
    }
}

/// 私有字段：初值是新建的集合，只在这个文件里用到。要看整个文件（`view` 是整个文件）。
pub(crate) fn mismatched_collection_fields(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let db = view.db;
    let mut candidates: Vec<(hir::FieldId, ast::Name, bool)> = Vec::new();
    for field_decl in view.nodes().filter_map(ast::FieldDecl::cast) {
        let declarators: Vec<_> = field_decl.declarators().collect();
        let [declarator] = declarators.as_slice() else {
            continue;
        };
        let Some(mods) = field_decl.modifier_list() else {
            continue;
        };
        if !mods.has(SyntaxKind::PRIVATE_KW) || mods.annotations().next().is_some() {
            continue;
        }
        let Some(ast::Expr::NewExpr(new)) = declarator.initializer() else {
            continue;
        };
        if new
            .syntax()
            .children()
            .any(|c| c.kind() == SyntaxKind::CLASS_BODY)
        {
            continue;
        }
        // 带注解的类（框架、Lombok 会读字段）、可序列化的类都不看
        let annotated_class = field_decl.syntax().ancestors().any(|a| {
            ast::TypeDecl::cast(a)
                .and_then(|d| d.modifier_list())
                .is_some_and(|m| m.annotations().next().is_some())
        });
        if annotated_class {
            continue;
        }
        let Some(hir::BodyId::Field(field)) = view.body_of(declarator.syntax()) else {
            continue;
        };
        let serializable = hir::lookup_class(db, view.platform, "java/io/Serializable")
            .is_some_and(|s| {
                hir::find_super(db, view.platform, &Ty::class(field.class), s).is_some()
            });
        if serializable {
            continue;
        }
        let ty = hir::field_ty(db, field);
        if !is_collection(db, view.platform, &ty) {
            continue;
        }
        let Some(name) = declarator.name() else {
            continue;
        };
        let result = view.infer(hir::BodyId::Field(field));
        let fresh = fresh_empty(db, &result, &ast::Expr::NewExpr(new));
        candidates.push((field, name, fresh));
    }
    if candidates.is_empty() {
        return;
    }
    let mut usages: Vec<Usage> = candidates.iter().map(|_| Usage::default()).collect();
    let mut uses: Vec<usize> = vec![0; candidates.len()];
    for body in &view.bodies {
        let mut result: Option<std::sync::Arc<InferenceResult>> = None;
        for name_ref in body.node.descendants().filter_map(ast::NameRef::cast) {
            let text = name_ref.text();
            let Some(index) = candidates
                .iter()
                .position(|(_, n, _)| n.text() == text.as_str())
            else {
                continue;
            };
            let result = result.get_or_insert_with(|| body.result(view));
            let Some(Resolution::Field(found)) = result.resolution(name_ref.syntax().text_range())
            else {
                continue;
            };
            if *found != candidates[index].0 {
                continue;
            }
            let Some(parent) = name_ref.syntax().parent() else {
                continue;
            };
            // `list` 或者 `this.list` / `other.list`
            let expr = match parent.kind() {
                SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS => parent,
                _ => {
                    usages[index].escaped = true;
                    continue;
                }
            };
            uses[index] += 1;
            classify(&expr, &mut usages[index]);
        }
    }
    for (((_, name, fresh), usage), count) in candidates.iter().zip(&usages).zip(&uses) {
        if usage.escaped || *count == 0 {
            continue;
        }
        let text = name.text().to_string();
        let message = if usage.updated && !usage.queried {
            base_db::tr!(
                "集合 `{text}` 的内容只被修改，从来没有被读取",
                "Contents of collection `{text}` are updated, but never queried"
            )
        } else if usage.queried && !usage.updated && *fresh {
            base_db::tr!(
                "集合 `{text}` 从来没有添加过内容，查询的结果总是空的",
                "Contents of collection `{text}` are queried, but never updated"
            )
        } else {
            continue;
        };
        out.push(Diagnostic {
            range: name.syntax().text_range(),
            message,
            severity: Severity::Warning,
            code: DiagnosticCode::MismatchedCollection,
            unused: false,
        });
    }
}
