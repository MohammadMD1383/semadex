//! Introduce Parameter Object：把方法 / 构造器的几个形参收进一个新的记录或类。
//!
//! 新类建在方法所在的包里（和 Extract Interface 一样，暂不支持别的包）。被选中的形参在签名里
//! 换成一个形参对象，位置是第一个被选中的形参的位置；每个调用处的对应实参包成
//! `new Params(a, b)`；方法体里读这些形参的地方改成 `params.a()`（类是 `params.getA()`）。
//! 底层是修改签名的那套引擎（调用处、构造器链、枚举常量、文档注释），这里只多了"打包"。
//!
//! 编辑协议是两步：`info` 返回形参、建议的类名和问题；`edit` 按对话框的选择重新计算，
//! 服务器不保存状态。

use base_db::Db;
use hir::{class_data, ClassKind, Definition, Semantics, Ty};
use ide_db::imports::insert_import;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use super::{
    change_signature_edit_with, classes_in, declaration_at, dialog_param_ty, effective_visibility,
    in_local_class, sig_of, ChangeSignatureParameter, ChangeSignatureParameterEdit,
    ChangeSignatureRequest, Refactoring, SigParam,
};
use crate::{
    assists::{RefactorProblem, RefactorSeverity},
    FilePosition, SourceChange,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntroduceParameterObjectKind {
    Record,
    Class,
}

/// Info 的结果：对话框需要的形参、建议的类名、包，以及按默认选择计算时遇到的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterObjectInfo {
    pub is_constructor: bool,
    pub method_name: String,
    pub parameters: Vec<ChangeSignatureParameter>,
    pub suggested_class_name: String,
    pub suggested_parameter_name: String,
    pub package: String,
    pub problems: Vec<RefactorProblem>,
}

/// `introduceParameterObject` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntroduceParameterObjectRequest {
    /// 要收进对象的形参名，按声明的顺序成为对象的组件
    pub parameters: Vec<String>,
    pub class_name: String,
    /// 目前只能是方法所在的包；为 `None` 时用这个包
    pub package: Option<String>,
    pub kind: IntroduceParameterObjectKind,
    /// 方法里新形参的名字；为 `None` 时用类名首字母小写
    pub parameter_name: Option<String>,
}

/// 被打包的形参，以及它们在新类里的样子。
#[derive(Debug, Clone)]
pub(super) struct Pack {
    /// 被打包的形参在旧签名里的下标，升序
    pub indices: Vec<usize>,
    pub class_name: String,
    pub param_name: String,
    /// 每个被打包的形参对应的访问器调用，比如 `name()` 或 `getName()`
    pub accessors: Vec<String>,
    pub package: String,
    /// semadex: `new Range(` or `new Range<>(`
    pub creation: String,
}

impl Pack {
    /// 新签名里每个形参来自旧签名的哪一个；打包出来的形参没有来源。
    pub(super) fn mapping(&self, old_len: usize) -> Vec<Option<usize>> {
        let first = self.indices[0];
        let mut mapping = Vec::new();
        for i in 0..old_len {
            if i == first {
                mapping.push(None);
            } else if !self.indices.contains(&i) {
                mapping.push(Some(i));
            }
        }
        mapping
    }
}

fn error(message: String) -> RefactorProblem {
    RefactorProblem {
        severity: RefactorSeverity::Error,
        message,
    }
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn decapitalize(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map(|c| c.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

fn package_of(root: &SyntaxNode) -> String {
    ast::CompilationUnit::cast(root.clone())
        .and_then(|unit| unit.package())
        .and_then(|package| package.name())
        .map(|name| name.syntax().text().to_string())
        .unwrap_or_default()
}

/// 标识符 `name` 是否作为一个完整的词出现在 `text` 里。
fn mentions(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(name).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(is_ident)
            && !text[i + name.len()..].chars().next().is_some_and(is_ident)
    })
}

/// semadex: what the new class writes in its types.
struct Written<'a> {
    db: &'a dyn Db,
    file: base_db::SourceFile,
    /// The type variables, with their bounds
    type_params: Vec<(hir::TypeParamId, String)>,
    /// Classes in other classes, by their names for an import
    nested: Vec<String>,
    types: String,
}

impl Written<'_> {
    /// Takes the types in `node`, the parameter `name` or a type variable.
    fn add(&mut self, name: &str, node: &SyntaxNode) -> Result<(), String> {
        let db = self.db;
        let scope = Semantics::new(db).type_scope(self.file, node);
        let types = node.children().filter_map(ast::Type::cast);
        for written in types {
            let ty = hir::lower_type_ref(db, &scope, &hir::lower_type(&written));
            let text = written.syntax().text().to_string();
            self.types.push_str(&text);
            self.types.push(' ');
            let mut classes = Vec::new();
            classes_in(&ty, &mut classes);
            for class in classes {
                self.add_nested(name, class, &text)?;
            }
            let mut variables = Vec::new();
            type_params_in(&ty, &mut variables);
            for variable in variables {
                if self.type_params.iter().any(|(known, _)| *known == variable) {
                    continue;
                }
                let source = Definition::TypeParam(variable)
                    .source(db)
                    .filter(|source| source.file == self.file);
                let root = base_db::parse(db, self.file).syntax_node();
                let declared = source.and_then(|source| {
                    let element = root.covering_element(source.full_range);
                    let mut nodes = element.ancestors();
                    nodes.find(|n| n.kind() == SyntaxKind::TYPE_PARAM)
                });
                let Some(declared) = declared else {
                    return Err(base_db::tr!(
                        "形参 `{}` 的类型用到了找不到声明的类型变量",
                        "The type of `{}` uses a type variable that is declared elsewhere",
                        name
                    ));
                };
                self.type_params
                    .push((variable, declared.text().to_string()));
                self.add(name, &declared)?;
                for bounds in declared.children() {
                    self.add(name, &bounds)?;
                }
            }
        }
        Ok(())
    }

    fn add_nested(&mut self, name: &str, class: hir::ClassId, text: &str) -> Result<(), String> {
        let db = self.db;
        let Some(data) = class_data(db, class).filter(|d| d.is_source) else {
            return Ok(());
        };
        if !data.binary_name.contains('$') {
            return Ok(());
        }
        let hidden = || {
            base_db::tr!(
                "形参 `{}` 的类型是嵌套类型，新类里看不到它",
                "The type of `{}` is a nested type that the new class cannot see",
                name
            )
        };
        let same_package = package_of(&base_db::parse(db, self.file).syntax_node())
            == data.package().replace('/', ".");
        let mut outer = Some(class);
        while let Some(at) = outer {
            let data = class_data(db, at).ok_or_else(hidden)?;
            let is_public = data.flags.contains(hir::Modifiers::PUBLIC);
            let is_private = data.flags.contains(hir::Modifiers::PRIVATE);
            if is_private || !(is_public || same_package) {
                return Err(hidden());
            }
            outer = data
                .outer
                .as_ref()
                .and_then(|outer| hir::lookup_class(db, hir::Platform::of_class(db, at), outer));
        }
        let qualified = class.qualified_name(db);
        let is_simple = text
            .split('.')
            .next()
            .is_some_and(|first| mentions(first, &data.name));
        if is_simple && !self.nested.contains(&qualified) {
            if data.package().is_empty() || in_local_class(db, class) {
                return Err(hidden());
            }
            self.nested.push(qualified);
        }
        Ok(())
    }

    /// `<T extends Number>` for the class and `<T>` for its uses.
    fn type_params(&self) -> (String, String) {
        if self.type_params.is_empty() {
            return Default::default();
        }
        let all = self.type_params.iter();
        let declared: Vec<&str> = all.clone().map(|(_, text)| text.as_str()).collect();
        let names: Vec<String> = all
            .map(|(id, _)| hir::type_param_name(self.db, *id).to_string())
            .collect();
        (
            format!("<{}>", declared.join(", ")),
            format!("<{}>", names.join(", ")),
        )
    }
}

pub(crate) fn type_params_in(ty: &Ty, all: &mut Vec<hir::TypeParamId>) {
    match ty {
        Ty::TypeParam(id) => all.push(*id),
        Ty::Class(_, args) => args.iter().for_each(|arg| type_params_in(arg, all)),
        Ty::Array(element) => type_params_in(element, all),
        Ty::Wildcard(hir::Wildcard::Extends(bound) | hir::Wildcard::Super(bound)) => {
            type_params_in(bound, all);
        }
        Ty::Intersection(parts) => parts.iter().for_each(|part| type_params_in(part, all)),
        _ => {}
    }
}

pub(crate) fn introduce_parameter_object_info(
    db: &dyn Db,
    position: FilePosition,
) -> Option<ParameterObjectInfo> {
    let file = base_db::source_file(db, position.file_id)?;
    let root = base_db::parse(db, file).syntax_node();
    let decl = declaration_at(&root, position.offset)?;
    let mut sig = sig_of(&decl)?;
    effective_visibility(db, file, &decl, &mut sig);
    if sig.params.is_empty() {
        return None;
    }
    let base = if sig.is_ctor {
        sig.name.clone()
    } else {
        capitalize(&sig.name)
    };
    let suggested_class_name = format!("{base}Parameter");
    let suggested_parameter_name = decapitalize(&suggested_class_name);
    let package = package_of(&root);
    let movable: Vec<String> = sig
        .params
        .iter()
        .filter(|p| !p.varargs)
        .map(|p| p.name.clone())
        .collect();
    let request = IntroduceParameterObjectRequest {
        parameters: movable,
        class_name: suggested_class_name.clone(),
        package: None,
        kind: IntroduceParameterObjectKind::Record,
        parameter_name: None,
    };
    let problems = introduce_parameter_object_edit(db, position, &request)
        .err()
        .unwrap_or_default();
    Some(ParameterObjectInfo {
        is_constructor: sig.is_ctor,
        method_name: sig.name.clone(),
        parameters: sig
            .params
            .iter()
            .map(|param| ChangeSignatureParameter {
                name: param.name.clone(),
                ty: dialog_param_ty(param),
            })
            .collect(),
        suggested_class_name,
        suggested_parameter_name,
        package,
        problems,
    })
}

pub(crate) fn introduce_parameter_object_edit(
    db: &dyn Db,
    position: FilePosition,
    request: &IntroduceParameterObjectRequest,
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let fail = |message: String| vec![error(message)];
    let file = base_db::source_file(db, position.file_id).ok_or_else(|| {
        fail(base_db::tr!(
            "找不到这个文件",
            "The file could not be found"
        ))
    })?;
    let root = base_db::parse(db, file).syntax_node();
    let decl = declaration_at(&root, position.offset).ok_or_else(|| {
        fail(base_db::tr!(
            "光标不在方法或构造器的声明上",
            "The caret is not on a method or constructor declaration"
        ))
    })?;
    let mut old = sig_of(&decl).ok_or_else(|| {
        fail(base_db::tr!(
            "这个声明不能修改签名",
            "The signature of this declaration cannot be changed"
        ))
    })?;
    effective_visibility(db, file, &decl, &mut old);

    let class_name = request.class_name.trim();
    if !crate::rename::is_valid_identifier(class_name) {
        return Err(fail(base_db::tr!(
            "`{}` 不是合法的类名",
            "`{}` is not a valid class name",
            class_name
        )));
    }
    let param_name = match request.parameter_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => decapitalize(class_name),
    };
    if !crate::rename::is_valid_identifier(&param_name) {
        return Err(fail(base_db::tr!(
            "`{}` 不是合法的形参名",
            "`{}` is not a valid parameter name",
            param_name
        )));
    }
    let package = package_of(&root);
    if let Some(requested) = request.package.as_deref().filter(|p| *p != package) {
        return Err(fail(base_db::tr!(
            "目前只能把类建在方法所在的包 `{0}`，不能建在 `{1}`",
            "The class can only be created in the method's own package `{0}`, not `{1}`",
            package,
            requested
        )));
    }
    let binary = if package.is_empty() {
        class_name.to_owned()
    } else {
        format!("{}/{class_name}", package.replace('.', "/"))
    };
    if hir::lookup_class(db, crate::platform_at(db, position.file_id), &binary).is_some() {
        return Err(fail(base_db::tr!(
            "`{0}` 已经存在",
            "`{0}` already exists",
            class_name
        )));
    }

    let sema = Semantics::new(db);
    let class = sema.enclosing_class(file, &decl);
    if old.is_ctor
        && class
            .and_then(|c| class_data(db, c))
            .is_some_and(|d| d.kind == ClassKind::Record)
    {
        return Err(fail(base_db::tr!(
            "暂不支持记录的构造器",
            "Constructors of records are not supported"
        )));
    }
    let is_native = decl
        .children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|list| list.has(SyntaxKind::NATIVE_KW));
    if is_native {
        return Err(fail(base_db::tr!(
            "native 方法没有方法体，不支持",
            "The method is native: its code is not Java"
        )));
    }

    let mut indices: Vec<usize> = Vec::new();
    for name in &request.parameters {
        let Some(index) = old.params.iter().position(|p| p.name == *name) else {
            return Err(fail(base_db::tr!(
                "方法没有形参 `{}`",
                "The method has no parameter `{}`",
                name
            )));
        };
        if indices.contains(&index) {
            return Err(fail(base_db::tr!(
                "形参 `{}` 重复",
                "The parameter `{}` is listed twice",
                name
            )));
        }
        indices.push(index);
    }
    if indices.is_empty() {
        return Err(fail(base_db::tr!(
            "至少选择一个形参",
            "Select at least one parameter"
        )));
    }
    indices.sort_unstable();

    let mut written = Written {
        db,
        file,
        type_params: Vec::new(),
        nested: Vec::new(),
        types: String::new(),
    };
    for &i in &indices {
        let param = &old.params[i];
        written
            .add(&param.name, param.node.syntax())
            .map_err(fail)?;
    }
    let (declared, arguments) = written.type_params();

    let kept = |i: usize| !indices.contains(&i);
    let accessors: Vec<String> = indices
        .iter()
        .map(|&i| accessor(request.kind, &old.params[i]))
        .collect();
    let pack = Pack {
        indices: indices.clone(),
        class_name: class_name.to_owned(),
        param_name: param_name.clone(),
        accessors,
        package: package.clone(),
        creation: match written.type_params.is_empty() {
            true => format!("new {class_name}("),
            false => format!("new {class_name}<>("),
        },
    };

    let mut parameters = Vec::new();
    for (i, param) in old.params.iter().enumerate() {
        if i == indices[0] {
            parameters.push(ChangeSignatureParameterEdit {
                name: param_name.clone(),
                ty: format!("{class_name}{arguments}"),
                default_value: None,
            });
        }
        if kept(i) {
            parameters.push(ChangeSignatureParameterEdit {
                name: param.name.clone(),
                ty: dialog_param_ty(param),
                default_value: None,
            });
        }
    }
    let signature = ChangeSignatureRequest {
        is_constructor: old.is_ctor,
        modifier: old.visibility.clone().unwrap_or_default(),
        return_type: old.ret.clone().unwrap_or_default(),
        method_name: old.name.clone(),
        parameters,
        exceptions: old.throws.clone().unwrap_or_default(),
    };
    let mut change =
        change_signature_edit_with(db, position, &signature, Some(&pack), false).map_err(fail)?;
    let text = class_text(
        &root,
        &old.params,
        &indices,
        request.kind,
        (class_name, &declared),
        &package,
        &written,
    );
    change
        .file_creates
        .push((position.file_id, format!("{class_name}.java"), text));
    Ok(change)
}

fn accessor(kind: IntroduceParameterObjectKind, param: &SigParam) -> String {
    match kind {
        IntroduceParameterObjectKind::Record => format!("{}()", param.name),
        IntroduceParameterObjectKind::Class => {
            let is_boolean = param.ty == "boolean" && !param.varargs;
            let prefix = if is_boolean { "is" } else { "get" };
            format!("{prefix}{}()", capitalize(&param.name))
        }
    }
}

fn class_text(
    root: &SyntaxNode,
    params: &[SigParam],
    indices: &[usize],
    kind: IntroduceParameterObjectKind,
    (class_name, type_params): (&str, &str),
    package: &str,
    written: &Written<'_>,
) -> String {
    let selected: Vec<&SigParam> = indices.iter().map(|&i| &params[i]).collect();
    let components = selected
        .iter()
        .map(|p| {
            let dots = if p.varargs { "..." } else { "" };
            format!("{}{dots} {}", p.ty, p.name)
        })
        .collect::<Vec<_>>()
        .join(", ");
    let stored = |p: &SigParam| match p.varargs {
        true => format!("{}[]", p.ty),
        false => p.ty.clone(),
    };

    // 类型里用到的类，照搬原文件的 import
    let mut imports = Vec::new();
    if let Some(unit) = ast::CompilationUnit::cast(root.clone()) {
        for import in unit.imports() {
            if import.is_static() || import.is_module() {
                continue;
            }
            let Some(qualified) = import.name() else {
                continue;
            };
            let qualified = qualified.syntax().text().to_string();
            let used = import.is_on_demand()
                || qualified
                    .rsplit('.')
                    .next()
                    .is_some_and(|simple| mentions(&written.types, simple));
            if used {
                imports.push(import.syntax().text().to_string().trim().to_owned());
            }
        }
    }

    for nested in &written.nested {
        let import = format!("import {nested};");
        if !imports.contains(&import) {
            imports.push(import);
        }
    }

    let mut text = String::new();
    if !package.is_empty() {
        text.push_str(&format!("package {package};\n\n"));
    }
    for import in &imports {
        text.push_str(import);
        text.push('\n');
    }
    if !imports.is_empty() {
        text.push('\n');
    }
    match kind {
        IntroduceParameterObjectKind::Record => {
            text.push_str(&format!(
                "public record {class_name}{type_params}({components}) {{\n}}\n"
            ));
        }
        IntroduceParameterObjectKind::Class => {
            text.push_str(&format!("public class {class_name}{type_params} {{\n"));
            for p in &selected {
                text.push_str(&format!("    private final {} {};\n", stored(p), p.name));
            }
            text.push_str(&format!("\n    public {class_name}({components}) {{\n"));
            for p in &selected {
                text.push_str(&format!("        this.{0} = {0};\n", p.name));
            }
            text.push_str("    }\n");
            for p in &selected {
                text.push_str(&format!(
                    "\n    public {} {} {{\n        return {};\n    }}\n",
                    stored(p),
                    accessor(kind, p),
                    p.name
                ));
            }
            text.push_str("}\n");
        }
    }
    text
}

impl Refactoring<'_> {
    /// 旧形参 `i` 被收进了形参对象。
    pub(super) fn packs(&self, i: usize) -> bool {
        self.pack.as_ref().is_some_and(|p| p.indices.contains(&i))
    }

    /// 形参对象的类在别的包里的调用处需要 import；同包的不用。
    pub(super) fn import_pack_class(&mut self, file: base_db::SourceFile) {
        let Some(pack) = &self.pack else {
            return;
        };
        let root = base_db::parse(self.db, file).syntax_node();
        if package_of(&root) == pack.package {
            return;
        }
        let qualified = format!("{}.{}", pack.package, pack.class_name);
        let edit = insert_import(self.db, file, &qualified);
        self.edits.imports.push((file.file_id(self.db), edit));
    }

    /// 方法体里对被打包形参的读取：`a` 换成 `params.a()`。
    /// semadex: also in the methods that it overrides or that override it.
    pub(super) fn rewrite_packed_reads(
        &mut self,
        file: base_db::SourceFile,
        decl: &SyntaxNode,
    ) -> Result<(), String> {
        let db = self.db;
        let Some(pack) = self.pack.clone() else {
            return Ok(());
        };
        let has_others = self.family.len() > 1 || self.diamond_overrides_exist();
        if has_others && pack.creation.contains('<') {
            return Err(base_db::tr!(
                "形参的类型用到了类型变量，而这个方法有覆写或被覆写",
                "The types use a type variable, and the method overrides or is overridden"
            ));
        }
        let (Some(sig), Some(body)) = (
            super::sig_of(decl),
            decl.children().find(|n| n.kind() == SyntaxKind::BLOCK),
        ) else {
            return Ok(());
        };
        let (index, name) = (pack.indices[0], &pack.param_name);
        if super::body_local_conflict(db, file, decl, &sig, name, index).is_some() {
            return Err(base_db::tr!(
                "形参名 `{}` 与方法体里的局部变量重名",
                "The parameter name `{}` is already used by a local variable in the method body",
                pack.param_name
            ));
        }
        let params: Vec<ast::Param> = sig.params.iter().map(|p| p.node.clone()).collect();
        self.rewrite_reads_in(file, &params, &body, name)
    }

    /// semadex: reads of the packed ones of `params` in `body`, where the object is `object`.
    pub(super) fn rewrite_reads_in(
        &mut self,
        file: base_db::SourceFile,
        params: &[ast::Param],
        body: &SyntaxNode,
        object: &str,
    ) -> Result<(), String> {
        let db = self.db;
        let Some(pack) = self.pack.clone() else {
            return Ok(());
        };
        let is_packed = |name: &str| {
            let mut packed = pack.indices.iter().filter_map(|&i| params.get(i)?.name());
            packed.any(|param| param.text() == name)
        };
        for token in body
            .descendants_with_tokens()
            .filter_map(|e| e.into_token())
            .filter(|t| t.kind() == SyntaxKind::IDENT)
        {
            let name = token.text();
            if !is_packed(name) && name != object {
                continue;
            }
            let Some(name_ref) = token.parent().and_then(ast::NameRef::cast) else {
                continue;
            };
            let Some(name_expr) = name_ref
                .syntax()
                .parent()
                .filter(|p| p.kind() == SyntaxKind::NAME_EXPR)
            else {
                continue;
            };
            let target = match self.sema.classify_name_ref(file, &name_ref) {
                Some(Definition::Local(local)) => {
                    let decl_range = hir::infer(db, local.body).local(local.id).decl_range;
                    pack.indices.iter().position(|&i| {
                        params
                            .get(i)
                            .is_some_and(|p| p.syntax().text_range().contains_range(decl_range))
                    })
                }
                _ => None,
            };
            let Some(k) = target else {
                if name == object {
                    return Err(base_db::tr!(
                        "形参名 `{}` 会遮住方法体里同名的符号",
                        "The parameter name `{}` would hide a symbol of the same name in the method body",
                        object
                    ));
                }
                continue;
            };
            if is_written(&name_expr) {
                return Err(base_db::tr!(
                    "形参 `{}` 在方法体里被赋值，不能收进对象",
                    "The parameter `{}` is assigned in the method body, so it cannot move into the object",
                    name
                ));
            }
            self.edits.replace(
                db,
                file,
                name_expr.text_range(),
                format!("{}.{}", object, pack.accessors[k]),
            );
        }
        Ok(())
    }

    fn diamond_overrides_exist(&self) -> bool {
        if !self.is_overridable() {
            return false;
        }
        let keys: Vec<_> = self
            .family_classes
            .iter()
            .map(|class| {
                (
                    *class,
                    smol_str::SmolStr::new(&self.old.name),
                    self.old.params.len(),
                )
            })
            .collect();
        !crate::navigation::diamond_anonymous_overrides_by_key(self.db, &keys).is_empty()
    }
}

/// 名字表达式是赋值的左边，或者是 `++` / `--` 的操作数。
fn is_written(name_expr: &SyntaxNode) -> bool {
    let Some(parent) = name_expr.parent() else {
        return false;
    };
    match parent.kind() {
        SyntaxKind::ASSIGN_EXPR => parent
            .first_child()
            .is_some_and(|first| first == *name_expr),
        SyntaxKind::POSTFIX_EXPR => true,
        SyntaxKind::UNARY_EXPR => {
            let text = parent.text().to_string();
            text.starts_with("++") || text.starts_with("--")
        }
        _ => false,
    }
}
