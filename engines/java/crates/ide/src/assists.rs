//! 代码操作：快速修复、生成代码、小型重构。
//!
//! 每个操作是一个函数：看光标 / 选区处的语法和语义，适用时返回一个带完整修改的 [`Assist`]。
//! 操作都很便宜（只看当前文件），所以直接算出修改，不做延迟解析。

use base_db::{Db, FileKind, SourceFile};
use hir::{
    all_methods, class_data, is_accessible, this_ty, ClassId, ClassKind, ClassOrigin, Definition,
    GenericOwner, Modifiers, Semantics, Ty, TypeParamId, Visibility,
};
use ide_db::{
    imports::insert_import,
    render,
    symbol_index::{binary_class_index, source_type_index},
    TextEdit,
};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{rename::SourceChange, FileId, FileRange};

mod builder;
mod create_members;
mod encapsulate;
mod exceptions;
mod extract_interface;
mod fields;
mod fixes;
mod inline_statements;
mod intentions;
mod introduce;
mod invert_boolean;
mod occurrences;
mod package_mismatch;
mod quick_fixes;
mod records;
mod refactor;
mod strings;
mod suppress;
mod surround;

pub(crate) use extract_interface::{extract_interface_edit, extract_interface_info};
pub use extract_interface::{
    ExtractInterfaceInfo, ExtractInterfaceMember, RefactorProblem, RefactorSeverity,
};
pub(crate) use invert_boolean::{
    invert_boolean_edit, invert_boolean_info, suggest_name as inverted_name, target as boolean_at,
};
pub use invert_boolean::{InvertBooleanInfo, InvertBooleanKind};
pub(crate) use refactor::{group_edits, list_element_removal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssistKind {
    QuickFix,
    Refactor,
    RefactorExtract,
    RefactorInline,
    RefactorRewrite,
    Generate,
    OrganizeImports,
    /// 一次应用整个文件里的安全修复（`source.fixAll`）
    FixAll,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assist {
    /// 稳定的标识，例如 `add_import`
    pub id: &'static str,
    pub label: String,
    pub kind: AssistKind,
    pub change: SourceChange,
    /// semadex: the name that the edits make up, which can be another (see [`with_name`]).
    pub new_name: Option<String>,
}

impl Assist {
    fn named(mut self, name: &str) -> Assist {
        self.new_name = Some(name.to_owned());
        self
    }
}

/// semadex: the change with another name for what it makes.
pub(crate) fn with_name(
    db: &dyn Db,
    range: FileRange,
    assist: &Assist,
    name: &str,
) -> Result<SourceChange, String> {
    if assist
        .new_name
        .as_deref()
        .is_none_or(|made_up| made_up == name)
    {
        return Ok(assist.change.clone());
    }
    if !is_plain_identifier(name) || !crate::rename::is_valid_identifier(name) {
        return Err(format!("`{name}` is no name for it"));
    }
    if let Some(file) = base_db::source_file(db, range.file_id) {
        let root = base_db::parse(db, file).syntax_node();
        let around = match root.covering_element(range.range) {
            syntax::SyntaxElement::Node(node) => Some(node),
            syntax::SyntaxElement::Token(token) => token.parent(),
        };
        // Every use of the name in the same method would mean something else.
        let member = around.iter().flat_map(|n| n.ancestors()).find(|n| {
            n.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT
                )
            })
        });
        let mut tokens = member
            .iter()
            .flat_map(|n| n.descendants_with_tokens())
            .filter_map(|e| e.into_token());
        let class = member
            .iter()
            .flat_map(|n| n.ancestors())
            .find_map(ast::TypeDecl::cast);
        let has_field = class.is_some_and(|c| fields_of(&c).iter().any(|f| f.name == name));
        if tokens.any(|t| t.kind() == SyntaxKind::IDENT && t.text() == name)
            || has_field && assist.id != "extract_method"
        {
            return Err(format!("`{name}` is something else there already"));
        }
    }
    let same = |all: &[Assist], wanted: &Assist| {
        let mut all = all.iter().filter(|a| a.id == wanted.id);
        all.position(|a| a.label == wanted.label)
    };
    let index = same(&assists(db, range), assist);
    let named = assists_named(db, range, Some(name)).0;
    let mut named = named.into_iter().filter(|a| a.id == assist.id);
    let found = index.and_then(|index| named.nth(index));
    found
        .map(|found| found.change)
        .ok_or_else(|| "the code has changed; ask for the fixes again".to_owned())
}

struct AssistCtx<'a> {
    db: &'a dyn Db,
    sema: Semantics<'a>,
    file: SourceFile,
    file_id: FileId,
    text: &'a str,
    root: SyntaxNode,
    range: TextRange,
    /// semadex: the name that was chosen for what an assist makes.
    name: Option<&'a str>,
    /// semadex: what isn't offered although it was asked for, and why.
    refused: std::cell::RefCell<Vec<Refused>>,
}

/// semadex: a refactoring that can't be done with the selected code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub label: String,
    pub kind: AssistKind,
    pub reason: String,
}

/// semadex: puts the name that was probably meant for one that doesn't exist.
fn did_you_mean(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let diagnostics = ide_diagnostics::cached_diagnostics(ctx.db, ctx.file);
    let here = diagnostics.iter().find(|d| {
        crate::did_you_mean::is_unknown(d.code) && d.range.contains_inclusive(ctx.range.start())
    });
    let Some(meant) = here.and_then(|d| crate::did_you_mean::meant(ctx.db, ctx.file, d)) else {
        return;
    };
    let label = base_db::tr!("改成 `{0}`", "Change to `{0}`", meant.name);
    let mut edits = vec![TextEdit {
        range: meant.range,
        new_text: meant.name,
    }];
    edits.extend(meant.edits);
    out.push(ctx.assist("did_you_mean", label, AssistKind::QuickFix, edits));
}

impl AssistCtx<'_> {
    fn refuse(&self, label: impl Into<String>, kind: AssistKind, reason: impl Into<String>) {
        self.refused.borrow_mut().push(Refused {
            label: label.into(),
            kind,
            reason: reason.into(),
        });
    }

    /// 所在文件的平台
    fn platform(&self) -> hir::Platform {
        hir::Platform::of_file(self.db, self.file)
    }

    fn assist(
        &self,
        id: &'static str,
        label: impl Into<String>,
        kind: AssistKind,
        edits: Vec<TextEdit>,
    ) -> Assist {
        Assist {
            id,
            label: label.into(),
            kind,
            change: SourceChange::single_file(self.file_id, edits),
            new_name: None,
        }
    }

    /// 偏移所在行的缩进。
    fn indent_at(&self, offset: TextSize) -> String {
        let pos = usize::from(offset).min(self.text.len());
        let line_start = self.text[..pos].rfind('\n').map_or(0, |i| i + 1);
        self.text[line_start..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    }

    /// 光标所在的最内层具名类及其声明节点。
    fn enclosing_class(&self) -> Option<(ClassId, ast::TypeDecl)> {
        let token = syntax::algo::pick_ident_token(&self.root, self.range.start())?;
        token
            .parent_ancestors()
            .filter_map(ast::TypeDecl::cast)
            .find_map(|decl| {
                let class = self.sema.class_of_decl(self.file, &decl)?;
                Some((class, decl))
            })
    }

    /// 往类体末尾（右花括号之前）插入成员。`members` 的每个元素是一个成员的各行（不含缩进）。
    fn insert_members(&self, decl: &ast::TypeDecl, members: &[Vec<String>]) -> Option<TextEdit> {
        insert_members_in(self.text, decl, members)
    }
}

/// semadex: what the selected code is part of.
struct Position {
    /// A label of a `switch`, or an argument of an annotation.
    constant: bool,
    /// The arguments of `this(…)` or `super(…)`.
    constructor_call: bool,
}

fn root_position(ctx: &AssistCtx<'_>) -> Position {
    let node = match ctx.root.covering_element(ctx.range) {
        syntax::SyntaxElement::Node(node) => Some(node),
        syntax::SyntaxElement::Token(token) => token.parent(),
    };
    let is_member = |n: &SyntaxNode| n.kind() == SyntaxKind::CLASS_BODY;
    let around: Vec<SyntaxKind> = node
        .iter()
        .flat_map(|n| n.ancestors())
        .take_while(|n| !is_member(n))
        .map(|n| n.kind())
        .collect();
    // The name of a class is no value.
    let name = node.iter().flat_map(|n| n.ancestors()).take(2);
    let name = name.into_iter().find_map(ast::NameExpr::cast);
    let is_type = !ctx.range.is_empty()
        && name.is_some_and(|name| {
            let name = name.name_ref();
            let meaning = name.and_then(|n| ctx.sema.classify_name_ref(ctx.file, &n));
            matches!(
                meaning,
                Some(Definition::Class(_) | Definition::Package(_) | Definition::TypeParam(_))
            )
        });
    Position {
        constant: is_type
            || around.contains(&SyntaxKind::SWITCH_LABEL)
            || around.contains(&SyntaxKind::ANNOTATION)
            // `while (true)` ends in another way than `while (extracted)`.
            || ctx.text[ctx.range].trim() == "true"
                && around.iter().any(|kind| {
                    matches!(
                        kind,
                        SyntaxKind::WHILE_STMT | SyntaxKind::DO_WHILE_STMT | SyntaxKind::FOR_STMT
                    )
                }),
        constructor_call: around.contains(&SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL),
    }
}

/// 偏移所在行的缩进。
fn indent_in(text: &str, offset: TextSize) -> String {
    let pos = usize::from(offset).min(text.len());
    let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    text[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

/// 往任意文件里某个类的类体末尾插入成员（`text` 是这个文件的内容）。
pub(crate) fn insert_members_in(
    text: &str,
    decl: &ast::TypeDecl,
    members: &[Vec<String>],
) -> Option<TextEdit> {
    let body = decl.body()?;
    let close = body
        .syntax()
        .last_token()
        .filter(|t| t.kind() == SyntaxKind::R_CURLY)?;
    let class_indent = indent_in(text, decl.name()?.syntax().text_range().start());
    let inner = format!("{class_indent}    ");

    let mut rendered = String::new();
    for member in members {
        rendered.push('\n');
        for line in member {
            if !line.is_empty() {
                rendered.push_str(&inner);
                rendered.push_str(line);
            }
            rendered.push('\n');
        }
    }

    let close_start = usize::from(close.text_range().start());
    let line_start = text[..close_start].rfind('\n').map_or(0, |i| i + 1);
    let only_whitespace_before = text[line_start..close_start].trim().is_empty();
    if only_whitespace_before && line_start > 0 {
        // 右花括号独占一行：插在这一行之前
        Some(TextEdit::insert(
            TextSize::from(line_start as u32),
            rendered,
        ))
    } else {
        // `class A {}` 这种写在一行里的类体
        Some(TextEdit::insert(
            close.text_range().start(),
            format!("{rendered}{class_indent}"),
        ))
    }
}

/// 类体里声明的实例字段（语法层面的信息：类型原文、是否 final、是否有初值）。
struct FieldInfo {
    name: String,
    ty: String,
    is_static: bool,
    is_final: bool,
    has_initializer: bool,
}

fn fields_of(decl: &ast::TypeDecl) -> Vec<FieldInfo> {
    let Some(body) = decl.body() else {
        return Vec::new();
    };
    let mut res = Vec::new();
    for field in body.syntax().children().filter_map(ast::FieldDecl::cast) {
        let Some(ty) = field.ty() else { continue };
        let ty_text = ty.syntax().text().to_string();
        let mods = field.modifier_list();
        let is_static = mods.as_ref().is_some_and(|m| m.has(SyntaxKind::STATIC_KW));
        let is_final = mods.as_ref().is_some_and(|m| m.has(SyntaxKind::FINAL_KW));
        for declarator in field.declarators() {
            let Some(name) = declarator.name() else {
                continue;
            };
            res.push(FieldInfo {
                name: name.text().to_string(),
                ty: format!("{ty_text}{}", "[]".repeat(declarator.extra_dims())),
                is_static,
                is_final,
                has_initializer: declarator.initializer().is_some(),
            });
        }
    }
    res
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// 访问器名字里的属性名（JavaBeans `Introspector.decapitalize` 的逆操作）：第二个字符是大写的名字
/// 原样保留（`pId` → `getpId`），`decapitalize` 才能还原；其余首字母大写（`x1` → `getX1`）。
fn bean_property(name: &str) -> String {
    if name.chars().nth(1).is_some_and(char::is_uppercase) {
        name.to_owned()
    } else {
        capitalize(name)
    }
}

// ---------------------------------------------------------------------------
// 快速修复
// ---------------------------------------------------------------------------

/// 排在 [`MAX_IMPORTS`] 以后的导入的标识。这种可以有几十个，协议层只给它们关联没解析的名字的诊断。
pub const ADD_IMPORT_MORE: &str = "add_import_more";

/// 同名的类先列这么多，不管是不是嵌套类。
const MAX_IMPORTS: usize = 8;
/// 连同后面接着列的顶层类，最多这么多。
const MAX_ALL_IMPORTS: usize = 50;

/// semadex: the types with this very name that the file can import, with what an import says.
pub(crate) fn types_named(
    db: &dyn Db,
    file: SourceFile,
    name: &str,
    annotation_position: bool,
) -> Vec<(String, Option<ClassId>)> {
    let platform = hir::Platform::of_file(db, file);
    let source = source_type_index(db, platform);
    let binary = binary_class_index(db, platform);
    // 按名字精确查全部同名类：模糊检索会截断，同名的嵌套类一多（Bean Validation 每个约束注解
    // 都有个嵌套的 `List`）就把 `java.util.List` 挤掉了
    source
        .exact(name)
        .into_iter()
        .chain(binary.exact(db, name))
        .filter_map(|entry| {
            let Definition::Class(class) = &entry.def else {
                return None;
            };
            // 只提供这个文件看得到的类（所在模块不依赖的模块和库里的不算）
            let visible = hir::lookup_class_from(db, Some(file), &class.binary_name(db))?;
            // 注解位置只提供注解类型：同名的嵌套类（Jackson 的 `*.Value`）不能当注解用，
            // 还会把真正的注解挤出候选上限
            if annotation_position
                && !class_data(db, visible).is_some_and(|data| data.kind == ClassKind::Annotation)
            {
                return None;
            }
            // semadex: nor what an import can't name.
            if ide_completion::is_internal_to_jdk(db, platform, visible)
                || !is_importable(db, visible, hir::file_scope(db, file).package())
            {
                return None;
            }
            Some((ide_db::imports::importable_name(db, *class)?, Some(visible)))
        })
        .collect()
}

/// semadex: whether files of `package` can import `class`.
fn is_importable(db: &dyn Db, class: ClassId, package: &str) -> bool {
    std::iter::successors(Some(class), |class| hir::outer_class(db, *class)).all(|class| {
        hir::class_header(db, class).is_none_or(|data| match data.flags.visibility() {
            hir::Visibility::Public => true,
            hir::Visibility::Private => false,
            _ => data.package() == package,
        })
    })
}

/// 光标在一个无法解析的简单类型名上：为每个同名的类提供"导入"。
fn add_import(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start()) else {
        return;
    };
    if token.kind() != SyntaxKind::IDENT {
        return;
    }
    let Some(name_ref) = token.parent().and_then(ast::NameRef::cast) else {
        return;
    };
    let Some(parent) = name_ref.syntax().parent() else {
        return;
    };
    // 注解名（`@Value`）的位置：只可能是注解类型，普通类写在这里编译不过
    let annotation_position = parent.kind() == SyntaxKind::QUALIFIED_NAME
        && parent
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::ANNOTATION);
    let is_simple_name = match parent.kind() {
        SyntaxKind::CLASS_TYPE => {
            ast::ClassType::cast(parent.clone()).is_some_and(|t| t.qualifier().is_none())
        }
        SyntaxKind::NAME_EXPR => true,
        SyntaxKind::QUALIFIED_NAME => {
            ast::QualifiedName::cast(parent.clone()).is_some_and(|q| q.qualifier().is_none())
                && annotation_position
        }
        _ => false,
    };
    if !is_simple_name || ctx.sema.classify_name_ref(ctx.file, &name_ref).is_some() {
        return;
    }
    let name = name_ref.text();
    // 类型名按惯例以大写字母开头；小写的多半是拼错的变量
    if !name.starts_with(|c: char| c.is_uppercase()) {
        return;
    }

    // 名字限定了成员访问（`Validation.buildDefaultValidatorFactory()`）时的成员名，以及是不是方法调用
    let member = parent.parent().and_then(|access| {
        let (receiver, member, is_call) = if let Some(call) = ast::MethodCall::cast(access.clone())
        {
            (call.receiver()?, call.name_ref()?, true)
        } else {
            let field = ast::FieldAccess::cast(access)?;
            (field.receiver()?, field.name_ref()?, false)
        };
        (*receiver.syntax() == parent).then(|| (member.text(), is_call))
    });

    let mut candidates = types_named(ctx.db, ctx.file, &name, annotation_position);
    // 标准库排在前面，JDK 内部包（`com.sun.*`、`sun.*`、`jdk.*`）排在最后
    fn rank(qualified: &str) -> u8 {
        if qualified.starts_with("java.util.") || qualified.starts_with("java.lang.") {
            0
        } else if qualified.starts_with("java.") || qualified.starts_with("javax.") {
            1
        } else if ["com.sun.", "sun.", "jdk."]
            .iter()
            .any(|prefix| qualified.starts_with(prefix))
        {
            3
        } else {
            2
        }
    }
    candidates.sort_by(|(a, _), (b, _)| (rank(a), a).cmp(&(rank(b), b)));
    // 导入名相同的不同类（`a.B.Probe` 和 `a$B.Probe`）看不出导入的是哪个
    candidates.dedup_by(|a, b| {
        let same = a.0 == b.0;
        if same && a.1 != b.1 {
            b.1 = None;
        }
        same
    });
    // 依赖里同名的嵌套类可以有几千个（`Builder`），会把要导入的那个挤出去：排在后面的顶层类也接着列。
    // 单独的名字（`x = Name`）要的是值，不列；有 `module-info.java` 时要看模块读不读得到，也不列
    let mut rest = candidates.split_off(candidates.len().min(MAX_IMPORTS));
    let type_position = parent.kind() != SyntaxKind::NAME_EXPR || member.is_some();
    if !rest.is_empty()
        && (!type_position
            || !in_source_root(ctx.db, ctx.file)
            || hir::has_module_info_file(ctx.db))
    {
        rest.clear();
    }
    // 名字限定了成员访问时，这几个里声明了这个静态成员的排在前面，其余保持原来的顺序；
    // 有一个说不准就整体照旧，免得把原来排第一的正确候选挤下去
    if let Some((member, is_call)) = member {
        let signals: Option<Vec<bool>> = candidates
            .iter()
            .map(|(_, class)| static_member_signal(ctx.db, (*class)?, &member, is_call))
            .collect();
        if let Some(signals) = signals {
            let mut keyed: Vec<_> = candidates.into_iter().zip(signals).collect();
            keyed.sort_by_key(|&(_, declares)| !declares);
            candidates = keyed.into_iter().map(|(candidate, _)| candidate).collect();
        }
    }
    let more = rest
        .into_iter()
        .filter(|(_, class)| class.is_some_and(|class| surely_importable(ctx, class)))
        .take(MAX_ALL_IMPORTS - MAX_IMPORTS)
        .map(|(qualified, _)| (ADD_IMPORT_MORE, qualified));
    let first = candidates
        .into_iter()
        .map(|(qualified, _)| ("add_import", qualified));
    for (id, qualified) in first.chain(more) {
        let edit = insert_import(ctx.db, ctx.file, &qualified);
        out.push(ctx.assist(
            id,
            base_db::tr!("导入 {qualified}", "Import {qualified}"),
            AssistKind::QuickFix,
            vec![edit],
        ));
    }
}

/// 文件在工程的源码根下。单独打开的文件不在，也不会和别的文件一起编译。
fn in_source_root(db: &dyn Db, file: SourceFile) -> bool {
    base_db::workspace(db)
        .files(db)
        .get(file.file_id(db))
        .is_some_and(|entry| {
            matches!(
                entry.kind,
                FileKind::Workspace {
                    module: Some(_),
                    ..
                }
            )
        })
}

/// 肯定能写进 import 的名字：有的 jar 里包名带 `-`、以数字开头或者是关键字。非 ASCII 的字符
/// Java 和 Rust 算不算字母不完全一样，不算在内。
fn is_plain_identifier(text: &str) -> bool {
    !text.starts_with(|c: char| c.is_ascii_digit())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(text, "" | "_")
        && SyntaxKind::from_keyword(text).is_none()
}

/// 是不是肯定能导入的公开顶层类。拿不准的（名字里有 `$` 的顶层类、JDK 的类）不算。
fn surely_importable(ctx: &AssistCtx<'_>, class: ClassId) -> bool {
    let db = ctx.db;
    let binary_name = class.binary_name(db);
    // 绝大多数是嵌套类，先排除
    if binary_name.contains('$') {
        return false;
    }
    let Some((package, name)) = binary_name.rsplit_once('/') else {
        return false;
    };
    let segments: Vec<hir::Name> = binary_name.split('/').map(Into::into).collect();
    let class_paths = base_db::workspace(db).class_paths(db);
    let platform = hir::Platform::of_file(db, ctx.file).index();
    if !segments.iter().all(|segment| is_plain_identifier(segment))
        || class_paths.view(platform).is_jdk_package(package)
    {
        return false;
    }
    let importable = match hir::class_origin(db, class) {
        Some(ClassOrigin::Binary { container }) => {
            class_paths.is_importable(container, &binary_name)
        }
        Some(ClassOrigin::Source { file, .. }) => {
            // 公开的类和文件不同名时 javac 不收
            in_source_root(db, file)
                && file.name(db) == name
                && class_data(db, class).is_some_and(|data| data.flags.contains(Modifiers::PUBLIC))
        }
        None => false,
    };
    // 同名的类会遮蔽包（`z.Outer` 是类时 `z.Outer.Name` 找的是它的成员）
    importable && hir::resolve_qualified_class_visible(db, ctx.file, &segments) == Some(class)
}

/// `类名.member` 的线索。`Some(true)`：类和外层类都是 public，类自己声明了这个 public static
/// 成员（方法调用只看方法，字段访问看字段、枚举常量和成员类型）。`Some(false)`：确定写不成，
/// 也就是自己没有同名成员，除了 `Object`（枚举是 `Enum`）没有父类型，也不会有隐式或注解处理器
/// 合成的同名成员。其余为 `None`。不看父类型：父类型随所在模块依赖的版本而变，继承和访问规则
/// 也看不全。
fn static_member_signal(db: &dyn Db, class: ClassId, member: &str, is_call: bool) -> Option<bool> {
    let data = class_data(db, class)?;
    let public = |flags: Modifiers| flags.visibility() == Visibility::Public;
    let declares = if is_call {
        data.methods.iter().any(|m| {
            !m.is_constructor && m.name == member && m.flags.is_static() && public(m.flags)
        })
    } else {
        data.fields.iter().any(|f| {
            f.name == member && (f.flags.is_static() || f.is_enum_constant()) && public(f.flags)
        }) || hir::nested_class(db, class, member)
            .and_then(|nested| class_data(db, nested))
            .is_some_and(|nested| public(nested.flags))
    };
    let accessible = std::iter::successors(Some(class), |c| hir::outer_class(db, *c))
        .all(|c| class_data(db, c).is_some_and(|d| public(d.flags)));
    if declares && accessible {
        return Some(true);
    }
    let named = data.methods.iter().any(|m| m.name == member)
        || data.fields.iter().any(|f| f.name == member)
        || data.nested.iter().any(|n| *n == member);
    let no_supers = data.interfaces.is_empty()
        && match data.kind {
            // 枚举隐式的 `values()`、`valueOf()`，父类 `Enum` 的静态方法只有 `valueOf`，成员类型 `EnumDesc`
            ClassKind::Enum => !matches!(member, "values" | "valueOf" | "EnumDesc"),
            _ => data
                .superclass
                .as_ref()
                .is_none_or(|sup| *sup == hir::TypeRef::class("java/lang/Object")),
        };
    // 带注解的源码类可能有 Lombok 合成的静态成员
    let lacks = !named && no_supers && !(data.is_source && !data.annotations.is_empty());
    lacks.then_some(false)
}

/// 整理 import：去掉未使用和重复的，模块导入、普通 import 与静态 import 各自按字母序排列。
fn organize_imports(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let cu = ast::CompilationUnit::cast(ctx.root.clone());
    let Some(cu) = cu else { return };
    let imports: Vec<ast::ImportDecl> = cu.imports().collect();
    let (Some(first), Some(last)) = (imports.first(), imports.last()) else {
        return;
    };
    let used = ide_diagnostics::used_identifiers_in_file(ctx.db, ctx.file);

    let mut modules: Vec<String> = Vec::new();
    let mut entries: Vec<(String, bool, String)> = Vec::new();
    for import in &imports {
        let Some(name) = import.name() else { continue };
        // 模块导入总是保留（看不出用没用到）
        if import.is_module() {
            modules.push(format!("import module {};", name.text()));
            continue;
        }
        let segments = name.segments();
        let Some(last_segment) = segments.last() else {
            continue;
        };
        let on_demand = import.is_on_demand();
        if !on_demand && !used.contains(last_segment.as_str()) {
            continue;
        }
        let path = if on_demand {
            format!("{}.*", name.text())
        } else {
            name.text()
        };
        let text = if import.is_static() {
            format!("import static {path};")
        } else {
            format!("import {path};")
        };
        entries.push((path, import.is_static(), text));
    }
    // 配置了合并成通配符 import 的阈值时，按阈值合并 / 展开
    let entries = match ide_db::imports::import_on_demand_threshold(ctx.db, ctx.file) {
        Some(threshold) => {
            ide_db::imports::apply_on_demand_threshold(ctx.db, ctx.file, entries, &used, threshold)
        }
        None => entries,
    };
    let entries = match ide_db::imports::static_import_on_demand_threshold(ctx.db, ctx.file) {
        Some(threshold) => ide_db::imports::apply_static_on_demand_threshold(
            ctx.db, ctx.file, entries, &used, threshold,
        ),
        None => entries,
    };
    // 分组和顺序按 `.editorconfig` 的 `ij_java_imports_layout`，没有时普通 import 在前、静态 import 在后
    let new_text = ide_db::imports::import_layout(ctx.db, ctx.file).arrange(modules, entries);

    let range = TextRange::new(
        first.syntax().text_range().start(),
        last.syntax().text_range().end(),
    );
    let old_text = &ctx.text[usize::from(range.start())..usize::from(range.end())];
    if old_text == new_text {
        return;
    }
    out.push(ctx.assist(
        "organize_imports",
        base_db::trs!("整理 import", "Organize imports"),
        AssistKind::OrganizeImports,
        vec![TextEdit::replace(range, new_text)],
    ));
}

// ---------------------------------------------------------------------------
// 生成
// ---------------------------------------------------------------------------

fn generate_constructor(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some((class, decl)) = ctx.enclosing_class() else {
        return;
    };
    let Some(data) = class_data(ctx.db, class) else {
        return;
    };
    if data.kind != ClassKind::Class {
        return;
    }
    let fields: Vec<FieldInfo> = fields_of(&decl)
        .into_iter()
        .filter(|f| !f.is_static && !(f.is_final && f.has_initializer))
        .collect();
    let Some((super_params, imports)) = super_constructor_params(ctx, class, &decl) else {
        return;
    };
    // 父类构造器的形参和字段同名时，赋值和 `super(...)` 分不清，不提供
    let super_names: Vec<&str> = super_params
        .iter()
        .map(|p| p.rsplit(' ').next().unwrap_or(""))
        .collect();
    if fields
        .iter()
        .any(|f| super_names.contains(&f.name.as_str()))
    {
        return;
    }
    // 已经有参数个数相同的显式构造器就不再提供
    let arity = super_params.len() + fields.len();
    let exists = data
        .constructors()
        .any(|(_, ctor)| ctor.params.len() == arity && ctor.decl != data.decl);
    if exists {
        return;
    }
    let params: Vec<String> = super_params
        .iter()
        .cloned()
        .chain(fields.iter().map(|f| format!("{} {}", f.ty, f.name)))
        .collect();
    let mut lines = vec![format!("public {}({}) {{", data.name, params.join(", "))];
    if !super_params.is_empty() {
        lines.push(format!("    super({});", super_names.join(", ")));
    }
    lines.extend(
        fields
            .iter()
            .map(|f| format!("    this.{0} = {0};", f.name)),
    );
    lines.push("}".to_owned());
    let mut made = vec![lines];
    // semadex: the constructor that a class has without writing one goes away.
    let is_implicit = !data.constructors().any(|(_, ctor)| ctor.decl != data.decl);
    if arity > 0 && is_implicit && needs_no_arguments(ctx, class, &data.name) {
        made.insert(0, vec![format!("public {}() {{}}", data.name)]);
    }
    let Some(edit) = ctx.insert_members(&decl, &made) else {
        return;
    };
    let mut edits = vec![edit];
    edits.extend(imports);
    edits.sort_by_key(|e| e.range.start());
    out.push(ctx.assist(
        "generate_constructor",
        base_db::trs!("生成构造器", "Generate constructor"),
        AssistKind::Generate,
        edits,
    ));
}

/// semadex: whether some file makes an object of `class` without arguments, or extends it.
fn needs_no_arguments(ctx: &AssistCtx<'_>, class: ClassId, name: &str) -> bool {
    let needs = |text: &str| {
        let mut words = text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$');
        let mut before = "";
        let extends = words.any(|word| {
            let found = word == name && before == "extends";
            before = if word.is_empty() { before } else { word };
            found
        });
        let made = text.match_indices(name).any(|(at, _)| {
            let rest = text[at + name.len()..].trim_start();
            let rest = rest.strip_prefix("<>").unwrap_or(rest).trim_start();
            let is_empty = rest
                .strip_prefix('(')
                .is_some_and(|r| r.trim_start().starts_with(')'));
            is_empty && text[..at].trim_end().ends_with("new") || rest.starts_with("::new")
        });
        extends || made
    };
    if needs(ctx.text) {
        return true;
    }
    let users = ide_db::search::find_references(ctx.db, &Definition::Class(class));
    let files: rustc_hash::FxHashSet<_> = users.iter().map(|user| user.file_id).collect();
    files
        .into_iter()
        .any(|file| base_db::source_file(ctx.db, file).is_some_and(|file| needs(file.text(ctx.db))))
}

/// 生成的构造器怎么调用父类构造器：父类有可用的无参构造器时靠隐式的 `super()`，返回空的形参；
/// 否则父类只有一个可用的构造器时返回它的形参（`类型 名字`，类型按父类的类型实参替换）和需要的
/// import。有多个可选、没有可用的，或者要调用的构造器声明了 `throws` 时返回 `None`。
fn super_constructor_params(
    ctx: &AssistCtx<'_>,
    class: ClassId,
    decl: &ast::TypeDecl,
) -> Option<(Vec<String>, Vec<TextEdit>)> {
    let db = ctx.db;
    let supertypes = hir::class_supertypes(db, class);
    let Some(Ty::Class(sup, args)) = supertypes.first() else {
        return Some((Vec::new(), Vec::new()));
    };
    let sup_data = class_data(db, *sup)?;
    if sup_data.is_interface() || sup_data.constructors().next().is_none() {
        return Some((Vec::new(), Vec::new()));
    }
    let usable: Vec<u32> = sup_data
        .constructors()
        .filter(|(_, ctor)| is_accessible(db, ctor.flags, *sup, Some(class)))
        .map(|(idx, _)| idx)
        .collect();
    let no_arg = usable.iter().copied().find(|idx| {
        let ctor = &sup_data.methods[*idx as usize];
        ctor.params.is_empty() || (ctor.params.len() == 1 && ctor.is_varargs())
    });
    let (idx, explicit) = match (no_arg, usable.as_slice()) {
        (Some(idx), _) => (idx, false),
        (None, [only]) => (*only, true),
        _ => return None,
    };
    let method = hir::MethodId { class: *sup, idx };
    let sig = hir::method_sig(db, method);
    if !sig.throws.is_empty() {
        return None;
    }
    if !explicit {
        return Some((Vec::new(), Vec::new()));
    }
    // semadex: the type parameters of a constructor have no meaning outside of it.
    if !sup_data.methods[idx as usize].type_params.is_empty() {
        return None;
    }
    let subst = hir::Subst::for_class(db, ctx.platform(), *sup, args);
    let tys: Vec<Ty> = sig.params.iter().map(|ty| ty.subst(&subst)).collect();
    if tys.iter().any(|ty| ty.contains_unknown()) {
        return None;
    }
    let ty_refs: Vec<&Ty> = tys.iter().collect();
    let imports = fixes::imports_for_types(ctx, &ty_refs, decl.syntax())?;
    Some((render::method_params(db, method, &subst), imports))
}

fn generate_accessors(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some((class, decl)) = ctx.enclosing_class() else {
        return;
    };
    let Some(data) = class_data(ctx.db, class) else {
        return;
    };
    if !matches!(data.kind, ClassKind::Class | ClassKind::Enum) {
        return;
    }
    let has_method = |name: &str, arity: usize| {
        data.methods
            .iter()
            .any(|m| !m.is_constructor && m.name == name && m.params.len() == arity)
    };
    let mut getters: Vec<Vec<String>> = Vec::new();
    let mut setters: Vec<Vec<String>> = Vec::new();
    for field in fields_of(&decl).into_iter().filter(|f| !f.is_static) {
        let property = bean_property(&field.name);
        let getter = if field.ty == "boolean" {
            format!("is{property}")
        } else {
            format!("get{property}")
        };
        if !has_method(&getter, 0) {
            getters.push(vec![
                format!("public {} {getter}() {{", field.ty),
                format!("    return {};", field.name),
                "}".to_owned(),
            ]);
        }
        let setter = format!("set{property}");
        if !field.is_final && !has_method(&setter, 1) {
            setters.push(vec![
                format!("public void {setter}({} {}) {{", field.ty, field.name),
                format!("    this.{0} = {0};", field.name),
                "}".to_owned(),
            ]);
        }
    }
    if !getters.is_empty() {
        if let Some(edit) = ctx.insert_members(&decl, &getters) {
            out.push(ctx.assist(
                "generate_getters",
                base_db::trs!("生成 getter", "Generate getter"),
                AssistKind::Generate,
                vec![edit],
            ));
        }
    }
    if !getters.is_empty() || !setters.is_empty() {
        let mut both = getters;
        both.extend(setters);
        if let Some(edit) = ctx.insert_members(&decl, &both) {
            out.push(ctx.assist(
                "generate_getters_setters",
                base_db::trs!("生成 getter 和 setter", "Generate getter and setter"),
                AssistKind::Generate,
                vec![edit],
            ));
        }
    }
}

fn generate_object_methods(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some((class, decl)) = ctx.enclosing_class() else {
        return;
    };
    let Some(data) = class_data(ctx.db, class) else {
        return;
    };
    if data.kind != ClassKind::Class {
        return;
    }
    let declares = |name: &str, arity: usize| {
        data.methods
            .iter()
            .any(|m| m.decl != data.decl && m.name == name && m.params.len() == arity)
    };
    // semadex: a class above may not allow it.
    let above = all_methods(ctx.db, ctx.platform(), &this_ty(ctx.db, class));
    let is_final = |name: &str, arity: usize| {
        above.iter().any(|m| {
            let owner = class_data(ctx.db, m.id.class);
            let method = owner.and_then(|owner| owner.methods.get(m.id.idx as usize).cloned());
            method.is_some_and(|m| m.name == name && m.params.len() == arity && m.flags.is_final())
        })
    };
    let declares = |name: &str, arity: usize| declares(name, arity) || is_final(name, arity);
    let fields: Vec<FieldInfo> = fields_of(&decl)
        .into_iter()
        .filter(|f| !f.is_static)
        .collect();
    let name = data.name.as_str();

    if !declares("toString", 0) {
        let mut lines = vec![
            "@Override".to_owned(),
            "public String toString() {".to_owned(),
        ];
        if fields.is_empty() {
            lines.push(format!("    return \"{name}{{}}\";"));
        } else {
            lines.push(format!("    return \"{name}{{\""));
            for (idx, field) in fields.iter().enumerate() {
                let sep = if idx == 0 { "" } else { ", " };
                lines.push(format!("            + \"{sep}{0}=\" + {0}", field.name));
            }
            lines.push("            + '}';".to_owned());
        }
        lines.push("}".to_owned());
        if let Some(edit) = ctx.insert_members(&decl, &[lines]) {
            out.push(ctx.assist(
                "generate_to_string",
                base_db::trs!("生成 toString()", "Generate toString()"),
                AssistKind::Generate,
                vec![edit],
            ));
        }
    }

    if !declares("equals", 1) && !declares("hashCode", 0) {
        // `java.util.Objects` 要 Java 7，更低的级别手写判空和哈希
        let old_level = ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 7);
        let mut equals = vec![
            "@Override".to_owned(),
            "public boolean equals(Object o) {".to_owned(),
            "    if (this == o) return true;".to_owned(),
            "    if (o == null || getClass() != o.getClass()) return false;".to_owned(),
        ];
        if fields.is_empty() {
            equals.push("    return true;".to_owned());
        } else {
            equals.push(format!("    {name} that = ({name}) o;"));
            // 和形参 `o`、局部变量 `that` 同名的字段被它们遮蔽了，要写成 `this.字段`
            let comparisons: Vec<String> = fields
                .iter()
                .map(|f| {
                    let own = qualified_field(&f.name, &["o", "that"]);
                    let other = &f.name;
                    let primitive = matches!(
                        f.ty.as_str(),
                        "boolean" | "byte" | "char" | "short" | "int" | "long"
                    );
                    if primitive {
                        format!("{own} == that.{other}")
                    } else if f.ty == "float" {
                        format!("Float.compare({own}, that.{other}) == 0")
                    } else if f.ty == "double" {
                        format!("Double.compare({own}, that.{other}) == 0")
                    } else if f.ty.ends_with("[]") {
                        format!("java.util.Arrays.equals({own}, that.{other})")
                    } else if old_level {
                        format!(
                            "({own} == null ? that.{other} == null : {own}.equals(that.{other}))"
                        )
                    } else {
                        format!("java.util.Objects.equals({own}, that.{other})")
                    }
                })
                .collect();
            equals.push(format!(
                "    return {};",
                comparisons.join("\n            && ")
            ));
        }
        equals.push("}".to_owned());
        // 上面拼接的换行要拆回独立的行，才能得到正确的缩进
        let equals: Vec<String> = equals
            .iter()
            .flat_map(|l| l.split('\n'))
            .map(str::to_owned)
            .collect();

        let mut hash = vec!["@Override".to_owned(), "public int hashCode() {".to_owned()];
        if !old_level {
            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            hash.push(format!(
                "    return java.util.Objects.hash({});",
                names.join(", ")
            ));
        } else if fields.is_empty() {
            hash.push("    return 0;".to_owned());
        } else {
            // 经典写法：`result = 31 * result + 字段的哈希`
            for (idx, f) in fields.iter().enumerate() {
                let field_hash = legacy_field_hash(&f.ty, &qualified_field(&f.name, &["result"]));
                if idx == 0 {
                    hash.push(format!("    int result = {field_hash};"));
                } else {
                    hash.push(format!("    result = 31 * result + {field_hash};"));
                }
            }
            hash.push("    return result;".to_owned());
        }
        hash.push("}".to_owned());
        if let Some(edit) = ctx.insert_members(&decl, &[equals, hash]) {
            out.push(ctx.assist(
                "generate_equals_hash_code",
                base_db::trs!(
                    "生成 equals() 和 hashCode()",
                    "Generate equals() and hashCode()"
                ),
                AssistKind::Generate,
                vec![edit],
            ));
        }
    }
}

/// 生成的代码里引用字段的写法：和生成的形参、局部变量（`taken`）同名时加上 `this.`。
fn qualified_field(name: &str, taken: &[&str]) -> String {
    if taken.contains(&name) {
        format!("this.{name}")
    } else {
        name.to_owned()
    }
}

/// 不用 `java.util.Objects` 时一个字段在 `hashCode()` 里的哈希表达式，与 `equals()` 的比较方式一致：
/// 浮点数按位比较，数组按元素比较，引用类型判空后调用 `hashCode()`。只用 Java 5 就有的 API。
fn legacy_field_hash(ty: &str, name: &str) -> String {
    match ty {
        "boolean" => format!("({name} ? 1 : 0)"),
        "byte" | "char" | "short" | "int" => name.to_owned(),
        "long" => format!("(int) ({name} ^ ({name} >>> 32))"),
        "float" => format!("Float.floatToIntBits({name})"),
        "double" => format!(
            "(int) (Double.doubleToLongBits({name}) ^ (Double.doubleToLongBits({name}) >>> 32))"
        ),
        _ if ty.ends_with("[]") => format!("java.util.Arrays.hashCode({name})"),
        _ => format!("({name} != null ? {name}.hashCode() : 0)"),
    }
}

/// 非抽象类里还没有实现的抽象方法：生成桩。
fn implement_methods(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let db = ctx.db;
    let Some((class, decl)) = ctx.enclosing_class() else {
        return;
    };
    let Some(data) = class_data(db, class) else {
        return;
    };
    if data.is_interface() {
        return;
    }
    // semadex: the constants of an enum implement what it leaves open.
    let by_constants = decl.body().is_some_and(|body| {
        let mut constants = body.syntax().children().filter_map(ast::EnumConstant::cast);
        constants.any(|constant| constant.body().is_some())
    });
    if by_constants {
        return;
    }
    let needed = ide_diagnostics::methods_to_implement(db, ctx.platform(), class);
    let mut members: Vec<Vec<String>> = Vec::new();
    // 生成的签名里写出来的类型：在这个文件里看不见的要加 import
    let mut used_tys: Vec<Ty> = Vec::new();
    for candidate in all_methods(db, ctx.platform(), &this_ty(db, class)) {
        if candidate.id.class == class
            || needed
                .as_ref()
                .is_some_and(|needed| !needed.contains(&candidate.id))
        {
            continue;
        }
        let Some(owner) = class_data(db, candidate.id.class) else {
            continue;
        };
        let Some(method) = owner.methods.get(candidate.id.idx as usize) else {
            continue;
        };
        // `all_methods` 已按覆写关系去重：留下来的抽象方法就是没被实现的
        if !method.flags.is_abstract()
            || method.flags.is_static()
            || !is_accessible(db, method.flags, candidate.id.class, Some(class))
        {
            continue;
        }
        let params = render::method_params(db, candidate.id, &candidate.subst);
        let ret = candidate.ret_ty(db, ctx.platform());
        used_tys.push(ret.clone());
        used_tys.extend(candidate.param_tys(db, ctx.platform()));
        let visibility =
            if method.flags.visibility() == Visibility::Protected && !owner.is_interface() {
                "protected"
            } else {
                "public"
            };
        let type_params = if method.type_params.is_empty() {
            String::new()
        } else {
            let decls: Vec<String> = (0..method.type_params.len())
                .map(|idx| {
                    render::type_param_decl(
                        db,
                        TypeParamId {
                            owner: GenericOwner::Method(candidate.id),
                            idx: idx as u32,
                        },
                    )
                })
                .collect();
            format!("<{}> ", decls.join(", "))
        };
        let body = match &ret {
            Ty::Void => None,
            Ty::Primitive(hir::PrimitiveType::Boolean) => Some("return false;"),
            Ty::Primitive(_) => Some("return 0;"),
            _ => Some("return null;"),
        };
        let mut lines = vec![
            "@Override".to_owned(),
            format!(
                "{visibility} {type_params}{} {}({}) {{",
                ret.display(db),
                method.name,
                params.join(", ")
            ),
        ];
        if let Some(body) = body {
            lines.push(format!("    {body}"));
        }
        lines.push("}".to_owned());
        members.push(lines);
    }
    if members.is_empty() {
        return;
    }
    let count = members.len();
    let Some(edit) = ctx.insert_members(&decl, &members) else {
        return;
    };
    let mut edits = vec![edit];
    // 有类型的简单名被别的类型占用时没法靠 import 解决：照旧只插入方法
    let ty_refs: Vec<&Ty> = used_tys.iter().collect();
    if let Some(imports) = fixes::imports_for_types(ctx, &ty_refs, decl.syntax()) {
        edits.extend(imports);
        // 插在同一处的几条 import 按名字排好
        edits.sort_by(|a, b| (a.range.start(), &a.new_text).cmp(&(b.range.start(), &b.new_text)));
    }
    // 抽象类不必实现它们：不作为修复（灯泡）提供，只在 Generate / Implement Methods 里出现，
    // 和 IDEA 一样
    let kind = if data.flags.is_abstract() {
        AssistKind::Generate
    } else {
        AssistKind::QuickFix
    };
    out.push(ctx.assist(
        "implement_methods",
        base_db::tr!(
            "实现 {count} 个抽象方法",
            "Implement {count} abstract method(s)"
        ),
        kind,
        edits,
    ));
}

// ---------------------------------------------------------------------------
// 重构
// ---------------------------------------------------------------------------

/// 光标所在的表达式语句（光标在语句里或紧跟在 `;` 后面）的表达式。
fn statement_expr_at_caret(ctx: &AssistCtx<'_>) -> Option<ast::Expr> {
    syntax::algo::token_at_offset(&ctx.root, ctx.range.start())
        .find_map(|token| token.parent_ancestors().find_map(ast::ExprStmt::cast))
        .and_then(|stmt| stmt.expr())
}

/// 选中的表达式提取成局部变量；没有选区时，光标所在的整条调用 / `new` 语句赋值给新的局部变量。
/// `node` 所在的具名类及其外层类：这些类的类型参数在这里可以直接写出来。
fn enclosing_classes(ctx: &AssistCtx<'_>, node: &SyntaxNode) -> Vec<ClassId> {
    let mut classes = Vec::new();
    let mut current = ctx.sema.enclosing_class(ctx.file, node);
    while let Some(class) = current {
        classes.push(class);
        current = hir::outer_class(ctx.db, class);
    }
    classes
}

/// 菱形构造在没有目标类型时（`new HashMap<>().var`）推断不出被构造类的类型实参，类型里残留着
/// 那个类自己的类型参数 `HashMap<K, V>`，照写会生成作用域里没有的类型：换成 `Object`。
/// 提取位置在那个类里面时类型参数在作用域里，保留。
fn fill_unbound_class_params(
    db: &dyn Db,
    platform: hir::Platform,
    ty: &Ty,
    scope: &[ClassId],
) -> Ty {
    match ty {
        Ty::Class(class, args) => {
            let unbound = |arg: &Ty| {
                matches!(arg, Ty::TypeParam(param)
                    if param.owner == GenericOwner::Class(*class) && !scope.contains(class))
            };
            Ty::Class(
                *class,
                args.iter()
                    .map(|arg| {
                        if unbound(arg) {
                            Ty::object(db, platform)
                        } else {
                            fill_unbound_class_params(db, platform, arg, scope)
                        }
                    })
                    .collect(),
            )
        }
        Ty::Array(element) => Ty::Array(std::sync::Arc::new(fill_unbound_class_params(
            db, platform, element, scope,
        ))),
        other => other.clone(),
    }
}

fn extract_variable(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    // semadex: an agent that selected an expression is told why it can't be a variable.
    let refuse = |reason: &str| {
        if !ctx.range.is_empty() {
            let label = base_db::trs!("提取为局部变量", "Extract local variable");
            ctx.refuse(label, AssistKind::RefactorExtract, reason);
        }
    };
    let from_caret = ctx.range.is_empty();
    let (expr, range) = if from_caret {
        let Some(expr) = statement_expr_at_caret(ctx) else {
            return;
        };
        let range = expr.syntax().text_range();
        (expr, range)
    } else {
        // 选区去掉两端空白后必须正好是一个表达式
        let selected = &ctx.text[usize::from(ctx.range.start())..usize::from(ctx.range.end())];
        let leading = selected.len() - selected.trim_start().len();
        let trailing = selected.len() - selected.trim_end().len();
        let range = TextRange::new(
            ctx.range.start() + TextSize::from(leading as u32),
            ctx.range.end() - TextSize::from(trailing as u32),
        );
        if range.is_empty() {
            return;
        }
        let Some(expr) = syntax::algo::find_node_at_range::<ast::Expr>(&ctx.root, range) else {
            return;
        };
        if expr.syntax().text_range() != range {
            return;
        }
        (expr, range)
    };
    // 赋值的左侧提取出来没有意义
    let Some(parent) = expr.syntax().parent() else {
        return;
    };
    // 整条语句就是这个调用 / `new`（`a.b();`，也是后缀模板 `.var`）：像 IDEA 一样把语句本身变成
    // 声明 `T name = a.b();`。语句级的赋值、`i++` 不是值，不提取；不在块里（`if (c) a.b();`）
    // 的语句放不下声明。
    let whole_statement = parent.kind() == SyntaxKind::EXPR_STMT;
    if whole_statement
        && (!matches!(expr, ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_))
            || parent
                .parent()
                .is_none_or(|p| p.kind() != SyntaxKind::BLOCK))
    {
        return;
    }
    if parent.kind() == SyntaxKind::ASSIGN_EXPR
        && parent.first_child().as_ref() == Some(expr.syntax())
    {
        refuse("it is what gets the value");
        return;
    }
    // 所在的语句必须直接位于块里，才有地方放新的声明
    let Some(stmt) = expr.syntax().ancestors().find(|n| {
        n.parent().is_some_and(|p| p.kind() == SyntaxKind::BLOCK) && ast::Stmt::can_cast(n.kind())
    }) else {
        refuse("no statement around it has a place for the variable before it");
        return;
    };
    // 提到语句之前必须仍然恰好求值一次：不能跨过条件求值、循环和 lambda
    if !hoistable(expr.syntax(), &stmt) {
        refuse("it runs only sometimes, or more than once, in its statement");
        return;
    }
    // 提到语句之前就跑到了同一条语句里排在它前面的部分之前：两边会互相影响时不提供
    if !whole_statement && reorders_evaluation(ctx, &expr, &stmt) {
        refuse("it would run before a part of the statement that can affect it");
        return;
    }
    // 用到的局部符号必须在语句之前就已声明（排除 `for` 的循环变量、同一条声明里靠前的变量、
    // 模式变量、lambda 形参）。整条语句变成声明（后缀 `.var`）不移动任何代码，语句内声明的
    // 局部符号照旧先于使用处，不受此约束。
    if !whole_statement && uses_inner_local(ctx, &expr, &stmt) {
        refuse("it uses a variable that its own statement declares");
        return;
    }

    let ty = ctx.sema.type_of_expr(ctx.file, &expr);
    // 声明里写的类型按简单名写出：需要时补上 import，简单名被占用时不提供
    let (ty_text, imports, filled) = match &ty {
        // semadex: `null` alone says nothing.
        Some(Ty::Void | Ty::Null) => {
            refuse("it has no value of a known type");
            return;
        }
        Some(ty) if !ty.contains_unknown() => {
            let scope = enclosing_classes(ctx, expr.syntax());
            let filled = fill_unbound_class_params(ctx.db, ctx.platform(), ty, &scope);
            let Some(imports) = fixes::imports_for_types(ctx, &[&filled], &stmt) else {
                return;
            };
            (filled.display(ctx.db), imports, Some(filled))
        }
        // `var` 要 Java 10，更低的级别退回 `Object`
        _ if ide_diagnostics::language_level(ctx.db, ctx.file).is_some_and(|l| l < 10) => {
            ("Object".to_owned(), Vec::new(), None)
        }
        _ => ("var".to_owned(), Vec::new(), None),
    };
    let decl_at = |at: &SyntaxNode, init: &ast::Expr, imports: Vec<TextEdit>| {
        let start = at.text_range().start();
        Declaration {
            at: start,
            indent: ctx.indent_at(start),
            init: init.syntax().text().to_string(),
            name: match ctx.name {
                Some(name) => name.to_owned(),
                None => fresh_local_name(init, at),
            },
            imports,
        }
    };
    let single = decl_at(&stmt, &expr, imports);
    // 像 IDEA 一样，"替换全部"的声明放在第一处出现之前：选中的不是第一处时，声明的位置、
    // 名字和 import 都按那一处算
    let all = occurrences::occurrences(ctx, &expr);
    let earlier = all
        .as_ref()
        .filter(|_| !whole_statement)
        .and_then(|all| earlier_anchor(ctx, all, &expr, &stmt))
        .and_then(|(first, anchor, others)| {
            let imports = match &filled {
                Some(ty) => fixes::imports_for_types(ctx, &[ty], &anchor)?,
                None => Vec::new(),
            };
            Some((decl_at(&anchor, &first, imports), others))
        });
    let (all, other_occurrences) = match earlier {
        Some((decl, others)) => (decl, others),
        None => {
            let others = all.map_or_else(Vec::new, |all| {
                let mut others = all.after(ctx, &stmt);
                others.retain(|r| *r != range);
                others
            });
            (single.clone(), others)
        }
    };
    let make_edits = |decl: &Declaration, others: &[TextRange]| {
        let name = decl.name.as_str();
        let mut edits = if whole_statement {
            vec![TextEdit::insert(
                range.start(),
                format!("{ty_text} {name} = "),
            )]
        } else {
            vec![
                TextEdit::insert(
                    decl.at,
                    format!("{ty_text} {name} = {};\n{}", decl.init, decl.indent),
                ),
                TextEdit::replace(range, name),
            ]
        };
        edits.extend(others.iter().map(|range| TextEdit::replace(*range, name)));
        edits.extend(decl.imports.iter().cloned());
        edits.sort_by_key(|e| e.range.start());
        edits
    };
    let label = if from_caret {
        base_db::trs!(
            "将语句赋值给新的局部变量",
            "Assign statement to new local variable"
        )
    } else {
        base_db::trs!("提取为局部变量", "Extract local variable")
    };
    out.push(
        ctx.assist(
            "extract_variable",
            label,
            AssistKind::RefactorExtract,
            make_edits(&single, &[]),
        )
        .named(&single.name),
    );
    let count = other_occurrences.len() + 1;
    if count > 1 {
        let label = if from_caret {
            base_db::tr!(
                "将语句赋值给新的局部变量（替换全部 {} 处）",
                "Assign statement to new local variable (replace all {} occurrences)",
                count
            )
        } else {
            base_db::tr!(
                "提取为局部变量（替换全部 {} 处）",
                "Extract local variable (replace all {} occurrences)",
                count
            )
        };
        out.push(
            ctx.assist(
                "extract_variable",
                label,
                AssistKind::RefactorExtract,
                make_edits(&all, &other_occurrences),
            )
            .named(&all.name),
        );
    }
}

/// 提取出来的局部变量的声明：插在哪、缩进、初值、名字和要补的 import。
#[derive(Clone)]
struct Declaration {
    at: TextSize,
    indent: String,
    init: String,
    name: String,
    imports: Vec<TextEdit>,
}

/// 把 `expr` 提到 `stmt` 之前，会不会和语句里原本先于它求值的部分（按源码顺序排在它前面的
/// 子表达式）互换顺序而改变结果：
/// - 前面有调用、`new`、对字段 / 数组元素的写：`expr` 不能再读字段、数组元素，不能调用方法；
/// - 前面写了局部变量：`expr` 不能用到它；
/// - `expr` 自己直接写了字段、数组元素或局部变量：前面不能读可变状态或用到被写的局部变量。
///
/// lambda 体、类体不在这里求值，不算。
fn reorders_evaluation(ctx: &AssistCtx<'_>, expr: &ast::Expr, stmt: &SyntaxNode) -> bool {
    let start = expr.syntax().text_range().start();
    let evaluated_here = |node: &SyntaxNode, top: &SyntaxNode| {
        !node
            .ancestors()
            .take_while(|a| a != top)
            .any(|a| matches!(a.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
    };
    let earlier: Vec<SyntaxNode> = stmt
        .descendants()
        .filter(|n| n.text_range().end() <= start && evaluated_here(n, stmt))
        .collect();
    if earlier.is_empty() {
        return false;
    }
    let inner: Vec<SyntaxNode> = expr
        .syntax()
        .descendants()
        .filter(|n| evaluated_here(n, expr.syntax()))
        .collect();
    let classify = |node: &SyntaxNode| {
        ast::NameRef::cast(node.clone()).and_then(|r| ctx.sema.classify_name_ref(ctx.file, &r))
    };
    // 被直接写的局部变量
    let written_locals = |nodes: &[SyntaxNode]| -> Vec<Definition> {
        nodes
            .iter()
            .filter_map(|n| match refactor::write_target(n) {
                Some(Some(ast::Expr::NameExpr(name))) => name
                    .name_ref()
                    .and_then(|r| ctx.sema.classify_name_ref(ctx.file, &r))
                    .filter(|d| matches!(d, Definition::Local(_))),
                _ => None,
            })
            .collect()
    };
    let mentions = |nodes: &[SyntaxNode], defs: &[Definition]| {
        !defs.is_empty()
            && nodes
                .iter()
                .any(|n| classify(n).is_some_and(|d| defs.contains(&d)))
    };

    let earlier_changes = earlier.iter().any(|n| refactor::may_change_state(ctx, n));
    // 调用、`new` 里读什么都有可能（不改变状态的 `String` / `Math` 方法除外）
    let expr_reads = inner.iter().any(|n| {
        refactor::reads_mutable_state(ctx, n)
            || (matches!(n.kind(), SyntaxKind::METHOD_CALL | SyntaxKind::NEW_EXPR)
                && refactor::may_change_state(ctx, n))
    });
    if earlier_changes && expr_reads {
        return true;
    }
    if mentions(&inner, &written_locals(&earlier)) {
        return true;
    }
    let expr_writes = inner.iter().any(|n| refactor::write_target(n).is_some());
    expr_writes
        && (earlier
            .iter()
            .any(|n| refactor::reads_mutable_state(ctx, n))
            || mentions(&earlier, &written_locals(&inner)))
}

/// 用到的局部符号是否在 `stmt` 里才声明（`for` 的循环变量、同一条声明里靠前的变量、
/// 模式变量、lambda 形参）：声明放到 `stmt` 之前时还看不到它们。
fn uses_inner_local(ctx: &AssistCtx<'_>, expr: &ast::Expr, stmt: &SyntaxNode) -> bool {
    let stmt_range = stmt.text_range();
    expr.syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .any(
            |name_ref| match ctx.sema.classify_name_ref(ctx.file, &name_ref) {
                Some(Definition::Local(local)) => {
                    let decl = hir::infer(ctx.db, local.body).local(local.id).decl_range;
                    // 声明在提取的表达式内部的 lambda 里（形参、lambda 体的局部变量）：
                    // 作用域出不了这个 lambda，跟着表达式一起移动，不算未声明
                    let in_extracted_lambda = expr
                        .syntax()
                        .descendants()
                        .filter(|n| n.kind() == SyntaxKind::LAMBDA_EXPR)
                        .any(|lambda| lambda.text_range().contains_range(decl));
                    stmt_range.contains_range(decl) && !in_extracted_lambda
                }
                _ => false,
            },
        )
}

/// 选中的 `expr` 前面还有等价的出现时，"替换全部"的声明位置：从最靠前的一处试起，取它自己
/// 所在、直接位于块里的那条语句（选中那一处时单个提取用的也是它），要求这个块同时包含选中处、
/// 那一处能提到语句之前、而且从那里替换仍然包括选中处。这样结果和直接选中那一处时的"替换全部"
/// 一样（IDEA 的 `getAnchorElementForMultipleExpressions` 也把声明放在第一处之前）。返回那一处、
/// 那条语句和除选中处之外要替换的范围；都不行时为 `None`，照旧从选中处所在的语句算。
fn earlier_anchor(
    ctx: &AssistCtx<'_>,
    all: &occurrences::Occurrences,
    expr: &ast::Expr,
    stmt: &SyntaxNode,
) -> Option<(ast::Expr, SyntaxNode, Vec<TextRange>)> {
    if !all.selected_replaceable {
        return None;
    }
    let selected = expr.syntax().text_range();
    let mut tried: Vec<SyntaxNode> = Vec::new();
    for first in all.exprs() {
        let range = first.syntax().text_range();
        if range.start() >= stmt.text_range().start() {
            break;
        }
        let Some(anchor) = first.syntax().ancestors().find(|n| {
            n.parent().is_some_and(|p| p.kind() == SyntaxKind::BLOCK)
                && ast::Stmt::can_cast(n.kind())
        }) else {
            continue;
        };
        if tried.contains(&anchor)
            || anchor
                .parent()
                .is_none_or(|block| !block.text_range().contains_range(selected))
            || first
                .syntax()
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::EXPR_STMT)
            || !hoistable(first.syntax(), &anchor)
            // `this(...)` / `super(...)` 之前不能有语句（Java 25 以前）
            || first
                .syntax()
                .ancestors()
                .take_while(|n| *n != anchor)
                .any(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
        {
            continue;
        }
        // 同一条语句里靠后的几处结果不会更好，被拒后不再试
        if !all.keeps(ctx, &anchor, expr.syntax())
            || reorders_evaluation(ctx, first, &anchor)
            || uses_inner_local(ctx, first, &anchor)
        {
            tried.push(anchor);
            continue;
        }
        let mut others = all.after(ctx, &anchor);
        others.retain(|r| *r != selected && *r != range);
        others.push(range);
        others.sort_by_key(|r| r.start());
        return Some((first.clone(), anchor, others));
    }
    None
}

/// 把 `expr` 提到 `stmt` 之前，它是否仍然恰好在原来的时机求值一次。
///
/// 沿着 `expr` 往上走到 `stmt`，途中只要经过下面的位置就不行：
/// `&&` / `||` 的右侧、`?:` 的两个分支、`if` 的分支语句、循环的条件 / 更新 / 循环体
/// （增强 `for` 的被迭代表达式只求值一次，可以）、lambda 体、`switch` 分支。
fn hoistable(expr: &SyntaxNode, stmt: &SyntaxNode) -> bool {
    let mut child = expr.clone();
    while child != *stmt {
        let Some(parent) = child.parent() else {
            return false;
        };
        let conditional = match parent.kind() {
            SyntaxKind::BINARY_EXPR => ast::BinaryExpr::cast(parent.clone()).is_some_and(|bin| {
                matches!(
                    bin.op_kind(),
                    Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
                ) && bin.rhs().is_some_and(|rhs| *rhs.syntax() == child)
            }),
            SyntaxKind::CONDITIONAL_EXPR => ast::ConditionalExpr::cast(parent.clone())
                .and_then(|c| c.condition())
                .is_none_or(|cond| *cond.syntax() != child),
            SyntaxKind::IF_STMT => ast::IfStmt::cast(parent.clone())
                .and_then(|s| s.condition())
                .is_none_or(|cond| *cond.syntax() != child),
            SyntaxKind::FOREACH_STMT => ast::ForeachStmt::cast(parent.clone())
                .and_then(|s| s.iterable())
                .is_none_or(|iter| *iter.syntax() != child),
            SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::SWITCH_CASE
            | SyntaxKind::SWITCH_BLOCK => true,
            _ => false,
        };
        if conditional {
            return false;
        }
        child = parent;
    }
    true
}

/// 提取出来的局部变量的名字：按表达式猜一个（`s.trim()` → `trim`，`getName()` → `name`，
/// `new Foo()` → `foo`），猜不出来就用 `extracted`；再避开所在方法体里出现过的所有标识符，
/// 这样既不会重复声明，也不会遮蔽后面用到的字段。
fn fresh_local_name(expr: &ast::Expr, stmt: &SyntaxNode) -> String {
    fn decapitalize(name: &str) -> String {
        let mut chars = name.chars();
        match chars.next() {
            Some(first) => first.to_lowercase().chain(chars).collect(),
            None => String::new(),
        }
    }
    fn strip_accessor_prefix(name: &str) -> String {
        for prefix in ["get", "is"] {
            if let Some(rest) = name.strip_prefix(prefix) {
                if rest.starts_with(|c: char| c.is_uppercase()) {
                    return decapitalize(rest);
                }
            }
        }
        name.to_owned()
    }
    let guess = match expr {
        ast::Expr::MethodCall(call) => call.name_ref().map(|n| strip_accessor_prefix(&n.text())),
        ast::Expr::FieldAccess(access) => access.name_ref().map(|n| n.text().to_string()),
        ast::Expr::NewExpr(new) => match new.ty() {
            Some(ast::Type::ClassType(ty)) => ty.segments().last().map(|s| decapitalize(s)),
            _ => None,
        },
        _ => None,
    };
    let base = guess
        .filter(|name| crate::rename::is_valid_identifier(name))
        .unwrap_or_else(|| "extracted".to_owned());

    // 整个成员体（方法、构造器、初始化块）里出现过的标识符
    let body = stmt
        .ancestors()
        .filter(|n| n.kind() == SyntaxKind::BLOCK)
        .find(|n| {
            n.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    SyntaxKind::METHOD_DECL
                        | SyntaxKind::CONSTRUCTOR_DECL
                        | SyntaxKind::INITIALIZER_BLOCK
                )
            })
        })
        .or_else(|| stmt.parent())
        .unwrap_or_else(|| stmt.clone());
    // 被调用的方法名不占用变量的名字空间，不算
    let is_called_method_name = |token: &syntax::SyntaxToken| {
        token
            .parent()
            .and_then(ast::NameRef::cast)
            .is_some_and(|name_ref| {
                name_ref
                    .syntax()
                    .parent()
                    .and_then(ast::MethodCall::cast)
                    .and_then(|call| call.name_ref())
                    .is_some_and(|n| n == name_ref)
            })
    };
    let taken: rustc_hash::FxHashSet<String> = body
        .descendants_with_tokens()
        .filter_map(|e| e.into_token())
        .filter(|t| t.kind() == SyntaxKind::IDENT && !is_called_method_name(t))
        .map(|t| t.text().to_owned())
        .collect();
    if !taken.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}{n}"))
        .find(|name| !taken.contains(name))
        .expect("总能找到没用过的名字")
}

/// `var x = ...` → 写出显式类型。
fn replace_var_with_type(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start()) else {
        return;
    };
    let Some(decl) = token.parent_ancestors().find_map(ast::LocalVarDecl::cast) else {
        return;
    };
    let Some(ast::Type::ClassType(class_ty)) = decl.ty() else {
        return;
    };
    if class_ty.segments().len() != 1 || class_ty.segments()[0] != "var" {
        return;
    }
    let mut declarators = decl.declarators();
    let (Some(declarator), None) = (declarators.next(), declarators.next()) else {
        return;
    };
    let Some(name) = declarator.name() else {
        return;
    };
    let Some(Definition::Local(local)) = ctx.sema.classify_name(ctx.file, &name) else {
        return;
    };
    let ty = hir::infer(ctx.db, local.body).local(local.id).ty.clone();
    if ty.contains_unknown() || matches!(ty, Ty::Null | Ty::Void | Ty::Intersection(_)) {
        return;
    }
    let edit = TextEdit::replace(class_ty.syntax().text_range(), ty.display(ctx.db));
    out.push(ctx.assist(
        "replace_var_with_type",
        base_db::trs!("把 var 替换为显式类型", "Replace var with explicit type"),
        AssistKind::RefactorRewrite,
        vec![edit],
    ));
}

/// 给覆写了父类型方法、却没有标注的方法加上 `@Override`。
fn add_override(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start()) else {
        return;
    };
    let Some(method_decl) = token
        .parent()
        .and_then(|p| p.parent())
        .and_then(ast::MethodDecl::cast)
    else {
        return;
    };
    // 只在方法名上提供
    if method_decl.name().map(|n| n.syntax().text_range()) != Some(token.text_range()) {
        return;
    }
    let annotated = method_decl.modifier_list().is_some_and(|mods| {
        mods.annotations().any(|a| {
            a.name()
                .is_some_and(|n| n.segments().last().is_some_and(|s| s == "Override"))
        })
    });
    if annotated {
        return;
    }
    let Some(method) = ctx.sema.method_of_decl(ctx.file, method_decl.syntax()) else {
        return;
    };
    let is_static = class_data(ctx.db, method.class)
        .and_then(|d| {
            d.methods
                .get(method.idx as usize)
                .map(|m| m.flags.contains(Modifiers::STATIC))
        })
        .unwrap_or(true);
    if is_static || crate::navigation::super_methods(ctx.db, method).is_empty() {
        return;
    }
    // 插在声明的第一个有效 token 之前（文档注释之后）
    let Some(first) = ast::support::first_token_in_subtree(method_decl.syntax()) else {
        return;
    };
    let start = first.text_range().start();
    let indent = ctx.indent_at(start);
    let edit = TextEdit::insert(start, format!("@Override\n{indent}"));
    out.push(ctx.assist(
        "add_override",
        base_db::trs!("添加 @Override", "Add @Override"),
        AssistKind::QuickFix,
        vec![edit],
    ));
}

pub(crate) fn assists(db: &dyn Db, range: FileRange) -> Vec<Assist> {
    assists_named(db, range, None).0
}

/// semadex: also what can't be done with the selected code.
pub(crate) fn assists_and_refused(db: &dyn Db, range: FileRange) -> (Vec<Assist>, Vec<Refused>) {
    assists_named(db, range, None)
}

/// Whether the place is in the code of a method or an initializer.
fn is_in_method(ctx: &AssistCtx<'_>) -> bool {
    let token = syntax::algo::token_at_offset(&ctx.root, ctx.range.start()).right_biased();
    let parent = token.and_then(|t| t.parent());
    let mut around = parent.iter().flat_map(|n| n.ancestors());
    around
        .find(|n| matches!(n.kind(), SyntaxKind::BLOCK | SyntaxKind::CLASS_BODY))
        .is_some_and(|n| n.kind() == SyntaxKind::BLOCK)
}

fn assists_named(db: &dyn Db, range: FileRange, name: Option<&str>) -> (Vec<Assist>, Vec<Refused>) {
    let Some(file) = base_db::source_file(db, range.file_id) else {
        return Default::default();
    };
    let text: &str = file.text(db);
    let root = base_db::parse(db, file).syntax_node();
    if !root.text_range().contains_range(range.range) {
        return Default::default();
    }
    let ctx = AssistCtx {
        db,
        sema: Semantics::new(db),
        file,
        file_id: range.file_id,
        text,
        root,
        range: range.range,
        name,
        refused: Default::default(),
    };
    let mut out = Vec::new();
    // 每个代码操作单独计时（`JA_DIAG_TIMING`），找慢的操作用
    macro_rules! run {
        ($($assist:path),* $(,)?) => {
            $(ide_diagnostics::timing::timed(concat!("assist::", stringify!($assist)), || {
                $assist(&ctx, &mut out)
            });)*
        };
    }
    // 由诊断驱动的快速修复：光标处没有任何诊断（缓存的结果）时整组跳过，
    // 免得每次移动光标都把各类检查重新跑一遍
    let diagnostic_here = ide_diagnostics::cached_diagnostics(db, file)
        .iter()
        .any(|d| {
            d.range.contains_inclusive(range.range.start())
                || d.range
                    .intersect(range.range)
                    .is_some_and(|r| !r.is_empty())
        });
    if diagnostic_here {
        run!(
            fixes::handle_exception,
            quick_fixes::remove_unused_symbol,
            quick_fixes::add_return,
            quick_fixes::simplify,
            quick_fixes::fix_array_misuse,
            quick_fixes::fix_probable_bug,
            quick_fixes::make_method_static,
            quick_fixes::convert_field_to_local,
            quick_fixes::remove_redundant_throws,
            quick_fixes::remove_unnecessary_boxing,
            quick_fixes::replace_with_diamond,
            quick_fixes::fix_redundancy,
            package_mismatch::fix_package_mismatch,
        );
    }
    run!(
        add_import,
        did_you_mean,
        package_mismatch::add_package_declaration,
        fixes::create_method,
        create_members::create_method_in_class,
        create_members::create_constructor,
        create_members::create_field_in_class,
        create_members::fix_extra_argument,
        create_members::change_parameter_type,
        fixes::create_variable,
        fixes::add_cast,
        fixes::add_missing_switch_cases,
        fixes::initialize_variable,
        fixes::replace_with_equals,
        quick_fixes::create_class,
        quick_fixes::import_static_member,
        quick_fixes::change_visibility,
        quick_fixes::remove_final,
        quick_fixes::change_type_to_match,
        quick_fixes::make_class_abstract,
        quick_fixes::optional_get_to_or_else_throw,
        suppress::suppress_warning,
        surround::surround_with,
        surround::split_or_merge_if,
        surround::replace_if_with_switch,
        strings::concat_to_format,
        strings::concat_to_text_block,
        strings::concat_loop_to_builder,
        implement_methods,
        add_override,
        refactor::extract_constant,
        encapsulate::encapsulate_field,
        extract_interface::extract_interface,
        fields::inline_constant,
        fields::generate_delegates,
        records::convert_to_record,
        refactor::inline_variable,
        refactor::inline_method,
        refactor::remove_unused_parameter,
        refactor::invert_if,
        refactor::move_parameter,
        refactor::pull_up_method,
        refactor::anonymous_to_lambda,
        replace_var_with_type,
        exceptions::catch_finally,
        intentions::add_braces,
        intentions::split_declaration,
        intentions::join_declaration,
        intentions::flip_binary,
        intentions::ternary_to_if,
        intentions::if_to_ternary,
        intentions::lambda_to_method_ref,
        intentions::method_ref_to_lambda,
        intentions::convert_to_enhanced_for,
        intentions::switch_to_arrow,
        intentions::switch_to_expression,
        intentions::field_from_parameter,
        intentions::demorgan,
        intentions::remove_redundant_else,
        intentions::replace_type_with_var,
        organize_imports,
    );
    // semadex: what is made for the class is no answer to code of a method.
    if !is_in_method(&ctx) {
        run!(
            generate_constructor,
            builder::generate_builder,
            generate_accessors,
            generate_object_methods,
        );
    }
    // semadex: only a constant can stand there.
    let before = root_position(&ctx);
    if !before.constant {
        if !before.constructor_call {
            run!(
                extract_variable,
                refactor::extract_method,
                fields::extract_field
            );
        }
        run!(introduce::introduce_parameter);
    }
    (out, ctx.refused.into_inner())
}

/// 整个文件里不改变行为的修复一次应用（保存时的 `source.fixAll`）：多余的写法、可以简化的
/// API 调用、不必要的装箱、可以用 `<>` 的类型实参。会改变行为的（比如给异常补上 `throw`、
/// 把 int 运算改成 long）和需要斟酌的（`Map` API、try-with-resources）不在其中。
/// 互相重叠的修复只取靠前的一个。没有可修的时为 `None`。
pub(crate) fn fix_all(db: &dyn Db, file_id: base_db::FileId) -> Option<Assist> {
    use ide_diagnostics::DiagnosticCode as Code;
    let file = base_db::source_file(db, file_id)?;
    let mut groups: Vec<Vec<TextEdit>> = Vec::new();
    for fix in ide_diagnostics::redundancy_fixes(db, file) {
        let excluded = matches!(
            fix.diagnostic.code,
            Code::MapApi
                | Code::TryWithResources
                | Code::ThrowableNotThrown
                | Code::IntMultiplicationToLong
        );
        if excluded || fix.edits.is_empty() {
            continue;
        }
        groups.push(
            fix.edits
                .into_iter()
                .map(|(range, text)| TextEdit::replace(range, text))
                .collect(),
        );
    }
    for (range, text) in ide_diagnostics::unnecessary_boxing_fixes(db, file) {
        groups.push(vec![TextEdit::replace(range, text)]);
    }
    for range in ide_diagnostics::redundant_diamond_ranges(db, file) {
        groups.push(vec![TextEdit::replace(range, "<>")]);
    }
    // 按每组最靠前的位置排序，和已经接受的编辑有重叠的整组放弃
    groups.sort_by_key(|group| group.iter().map(|e| e.range.start()).min());
    let mut accepted: Vec<TextEdit> = Vec::new();
    for group in groups {
        let overlaps = group.iter().any(|edit| {
            accepted.iter().any(|other| {
                edit.range
                    .intersect(other.range)
                    .is_some_and(|r| !r.is_empty())
                    || (edit.range.is_empty() && other.range.contains(edit.range.start()))
                    || (other.range.is_empty() && edit.range.contains(other.range.start()))
                    || edit.range == other.range
            })
        });
        if !overlaps {
            accepted.extend(group);
        }
    }
    if accepted.is_empty() {
        return None;
    }
    Some(Assist {
        new_name: None,
        id: "fix_all",
        label: base_db::trs!("修复文件里的全部问题", "Fix all problems in file").to_owned(),
        kind: AssistKind::FixAll,
        change: SourceChange::single_file(file_id, accepted),
    })
}
