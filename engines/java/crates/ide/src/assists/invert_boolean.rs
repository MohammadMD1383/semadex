//! Invert Boolean：把布尔局部变量、形参、字段或返回布尔的方法改成它的反义，并改名。
//!
//! 和 IntelliJ 一样：初始化式和每个赋给它的值取反（`true`/`false` 直接互换），方法的每个返回值
//! （包括覆写方法里的）取反，形参在每个调用点的实参取反；读到它的地方 `x` 变成 `!x`，
//! `!x` 变成 `x`，不会出现 `!!x`。有不能改写的用法（复合赋值、方法引用……）时拒绝并列出原因。
//!
//! 编辑协议是两步：`info` 返回符号、建议的新名字和问题；`edit` 按对话框里的名字重新计算，
//! 服务器不保存状态。

use base_db::{Db, SourceFile};
use hir::{class_data, ClassKind, Definition, LocalKind, Modifiers, Semantics, Ty};
use ide_db::{search::find_references, TextEdit};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use super::{RefactorProblem, RefactorSeverity};
use crate::{
    navigation::{definition_at, position_file},
    rename, FileId, FilePosition, SourceChange,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvertBooleanKind {
    Local,
    Parameter,
    Field,
    Method,
}

/// Info 的结果：对话框需要的符号、建议的新名字，以及按建议名字计算时遇到的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvertBooleanInfo {
    pub kind: InvertBooleanKind,
    pub name: String,
    pub suggested_name: String,
    pub problems: Vec<RefactorProblem>,
}

pub(crate) fn invert_boolean_info(
    db: &dyn Db,
    position: FilePosition,
) -> Option<InvertBooleanInfo> {
    let (def, kind) = target(db, position)?;
    let name = def.name(db)?.to_string();
    let suggested_name = suggest_name(&name);
    let problems = invert_boolean_edit(db, position, &suggested_name)
        .err()
        .unwrap_or_default();
    Some(InvertBooleanInfo {
        kind,
        name,
        suggested_name,
        problems,
    })
}

pub(crate) fn invert_boolean_edit(
    db: &dyn Db,
    position: FilePosition,
    new_name: &str,
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let (def, _) = target(db, position).ok_or_else(|| {
        vec![error(base_db::tr!(
            "光标处不是布尔局部变量、形参、字段或返回布尔的方法",
            "No boolean variable, parameter, field or method at the cursor"
        ))]
    })?;
    let old_name = def.name(db).map(|n| n.to_string()).unwrap_or_default();
    if old_name == new_name {
        return Err(vec![error(base_db::tr!(
            "新名字必须和 `{old_name}` 不同",
            "The new name must differ from `{old_name}`"
        ))]);
    }
    // semadex: the parameter of a record's constructor goes with its component, and one of
    // a method with those of the methods that override each other.
    let def = rename::rename_target(db, def);
    if let Some(problem) = unsupported(db, &def) {
        return Err(vec![problem]);
    }
    let boxed = declared_type(db, &def) != Some(Ty::BOOLEAN);
    let mut inv = Inverter {
        db,
        new_name: String::new(),
        boxed,
        files: FxHashMap::default(),
        values: Vec::new(),
        uses: Vec::new(),
        problems: Vec::new(),
    };
    match &def {
        Definition::Method(method) => {
            for member in rename::method_family(db, *method) {
                inv.collect_returns(member);
            }
            inv.collect_function_results(&rename::method_family(db, *method));
        }
        Definition::Local(local) => {
            let parameters = parameter_family(db, *local).map_err(|problem| vec![problem])?;
            for (method, index, parameter) in &parameters {
                inv.collect_arguments(*method, *index);
                if parameter == local {
                    continue;
                }
                let parameter = Definition::Local(*parameter);
                let name = parameter.name(db).map(|n| n.to_string());
                let name = name.unwrap_or_default();
                let new_name = match name == old_name {
                    true => new_name.to_owned(),
                    false => suggest_name(&name),
                };
                let Some(source) = parameter.source(db) else {
                    continue;
                };
                let position = FilePosition {
                    file_id: source.file.file_id(db),
                    offset: source.focus_range.start(),
                };
                inv.rename(position, &new_name)?;
            }
            if !parameters.is_empty() {
                let methods: Vec<_> = parameters.iter().map(|(method, ..)| *method).collect();
                inv.refuse_functions(&methods);
            }
        }
        Definition::Field(field) => inv.collect_record(*field),
        _ => {}
    }
    inv.rename(position, new_name)?;
    if !inv.problems.is_empty() {
        inv.problems.dedup();
        return Err(inv.problems);
    }
    let change = inv.finish();
    change.map_err(|problem| vec![problem])
}

fn error(message: String) -> RefactorProblem {
    RefactorProblem {
        severity: RefactorSeverity::Error,
        message,
    }
}

pub(crate) fn target(
    db: &dyn Db,
    position: FilePosition,
) -> Option<(Definition, InvertBooleanKind)> {
    let file = position_file(db, position)?;
    let (_, def) = definition_at(db, file, position.offset)?;
    let kind = match &def {
        Definition::Field(field) => {
            is_boolean(db, &hir::field_ty(db, *field)).then_some(InvertBooleanKind::Field)?
        }
        Definition::Method(method) => {
            let synthetic = hir::method_flags(db, *method)
                .is_some_and(|flags| flags.contains(Modifiers::SYNTHETIC));
            (!synthetic && is_boolean(db, &hir::method_sig(db, *method).ret))
                .then_some(InvertBooleanKind::Method)?
        }
        Definition::Local(local) => {
            let result = hir::infer(db, local.body);
            let data = result.local(local.id);
            if !is_boolean(db, &data.ty) {
                return None;
            }
            match data.kind {
                LocalKind::Local => InvertBooleanKind::Local,
                LocalKind::Param => InvertBooleanKind::Parameter,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((def, kind))
}

fn is_boolean(db: &dyn Db, ty: &Ty) -> bool {
    *ty == Ty::BOOLEAN || ty.unboxed(db) == Some(hir::PrimitiveType::Boolean)
}

fn declared_type(db: &dyn Db, def: &Definition) -> Option<Ty> {
    Some(match def {
        Definition::Field(field) => hir::field_ty(db, *field),
        Definition::Method(method) => hir::method_sig(db, *method).ret.clone(),
        Definition::Local(local) => hir::infer(db, local.body).local(local.id).ty.clone(),
        _ => return None,
    })
}

/// 有覆写关系的方法返回类型不同（`T get()`）时，别的实现返回的不是布尔值。
fn unsupported(db: &dyn Db, def: &Definition) -> Option<RefactorProblem> {
    let ty = declared_type(db, def)?;
    match def {
        Definition::Method(method) => rename::method_family(db, *method)
            .into_iter()
            .any(|member| hir::method_sig(db, member).ret != ty)
            .then(|| {
                error(base_db::tr!(
                    "它覆写的方法返回的不是布尔值",
                    "A method that it overrides, or that overrides it, returns another type"
                ))
            }),
        // semadex: nothing is `null` before the first assignment.
        Definition::Field(field) if ty != Ty::BOOLEAN => {
            let source = def.source(db)?;
            let root = base_db::parse(db, source.file).syntax_node();
            let name = root.covering_element(source.focus_range);
            let declarator = name.ancestors().find_map(ast::VariableDeclarator::cast)?;
            let is_final = hir::field_flags(db, *field).is_some_and(|flags| flags.is_final());
            (declarator.initializer().is_none() && !is_final).then(|| {
                error(base_db::tr!(
                    "字段在赋值之前是 `null`",
                    "The field is `null` before it gets a value"
                ))
            })
        }
        _ => None,
    }
}

/// 形参所属的方法、它的位置，以及与它有覆写关系的方法里同一位置的形参。
fn parameter_family(
    db: &dyn Db,
    local: hir::LocalDef,
) -> Result<Vec<(hir::MethodId, usize, hir::LocalDef)>, RefactorProblem> {
    if hir::infer(db, local.body).local(local.id).kind != LocalKind::Param {
        return Ok(Vec::new());
    }
    let hir::BodyId::Method(method) = local.body else {
        return Err(error(base_db::tr!(
            "找不到形参所属的方法",
            "Cannot find the method of this parameter"
        )));
    };
    let parameters = |method| -> Option<Vec<hir::LocalDef>> {
        let body = hir::BodyId::Method(method);
        let (_, node) = hir::body_syntax(db, body)?;
        let list = node.children().find_map(ast::ParamList::cast)?;
        let result = hir::infer(db, body);
        list.params()
            .map(|p| {
                let id = result.local_at_decl(p.name()?.syntax().text_range())?;
                Some(hir::LocalDef { body, id })
            })
            .collect()
    };
    let index = parameters(method)
        .and_then(|all| all.iter().position(|p| *p == local))
        .ok_or_else(|| {
            // 匿名类、局部类里的方法的形参：调用点找不到
            error(base_db::tr!(
                "暂不支持匿名类或局部类里的方法的形参",
                "Parameters of methods in anonymous or local classes are not supported"
            ))
        })?;
    let mut family = Vec::new();
    for member in rename::method_family(db, method) {
        let parameter = parameters(member).and_then(|all| all.get(index).copied());
        let same_type = parameter.is_some_and(|p| {
            let declared = |p: hir::LocalDef| hir::infer(db, p.body).local(p.id).ty.clone();
            declared(p) == declared(local)
        });
        let Some(parameter) = parameter.filter(|_| same_type) else {
            return Err(error(base_db::tr!(
                "有覆写关系的方法的形参不能改写",
                "The parameter of a method that it overrides, or that overrides it, cannot be rewritten"
            )));
        };
        family.push((member, index, parameter));
    }
    Ok(family)
}

/// 建议的新名字：`enabled` → `notEnabled`，`isReady` → `isNotReady`，反过来也一样。
pub(crate) fn suggest_name(name: &str) -> String {
    let after = |prefix: &str| {
        name.strip_prefix(prefix)
            .filter(|rest| rest.starts_with(char::is_uppercase))
    };
    for prefix in ["is", "has", "can", "should", "was", "will", "does"] {
        if let Some(rest) = after(prefix) {
            return match rest
                .strip_prefix("Not")
                .filter(|rest| rest.starts_with(char::is_uppercase))
            {
                Some(rest) => format!("{prefix}{rest}"),
                None => format!("{prefix}Not{rest}"),
            };
        }
    }
    if let Some(rest) = after("not") {
        let mut chars = rest.chars();
        let first = chars.next().map(|c| c.to_lowercase().to_string());
        return format!("{}{}", first.unwrap_or_default(), chars.as_str());
    }
    let mut chars = name.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    format!("not{}{}", first.unwrap_or_default(), chars.as_str())
}

/// 一个文件里的修改：互不重叠，新加的修改吞掉它覆盖的旧修改。
struct FileEdits {
    root: SyntaxNode,
    text: String,
    edits: Vec<(TextRange, String)>,
    /// 读到符号的表达式 → 它改名后、取反前的文本
    reads: FxHashMap<TextRange, String>,
}

impl FileEdits {
    fn insert(&mut self, range: TextRange, text: String) {
        self.edits.retain(|(r, _)| !range.contains_range(*r));
        self.edits.push((range, text));
    }

    fn node(&self, range: TextRange) -> Option<SyntaxNode> {
        self.root
            .covering_element(range)
            .ancestors()
            .find(|n| n.text_range() == range)
    }

    /// `range` 里的原文加上落在它里面的修改。
    fn edited(&self, range: TextRange) -> String {
        let mut inner: Vec<&(TextRange, String)> = self
            .edits
            .iter()
            .filter(|(r, _)| range.contains_range(*r))
            .collect();
        inner.sort_by_key(|(r, _)| r.start());
        let mut res = String::new();
        let mut at = range.start();
        for (r, text) in inner {
            res.push_str(&self.text[TextRange::new(at, r.start())]);
            res.push_str(text);
            at = r.end();
        }
        res.push_str(&self.text[TextRange::new(at, range.end())]);
        res
    }

    /// 取反后的表达式文本；表达式里已有的修改都算进去。
    fn negated(&self, sema: &Semantics<'_>, source: SourceFile, expr: &ast::Expr) -> String {
        let range = expr.syntax().text_range();
        if let Some(read) = self.reads.get(&range) {
            // 读到的地方已经变成了 `!y`，取反正好抵消
            return read.clone();
        }
        match expr.syntax().text().to_string().as_str() {
            "Boolean.TRUE" => return "Boolean.FALSE".to_owned(),
            "Boolean.FALSE" => return "Boolean.TRUE".to_owned(),
            _ => {}
        }
        match expr {
            ast::Expr::ParenExpr(paren) => {
                if let Some(inner) = paren.expr() {
                    return self.negated(sema, source, &inner);
                }
            }
            ast::Expr::UnaryExpr(unary) if is_bang(unary) => {
                if let Some(operand) = unary.operand().map(skip_parens) {
                    let operand_range = operand.syntax().text_range();
                    return match self.reads.get(&operand_range) {
                        // `!x` 已经改写成了 `y`，它的反面是 `!y`
                        Some(read) => format!("!{read}"),
                        None => self.edited(operand_range),
                    };
                }
            }
            ast::Expr::Literal(literal) => match literal.kind() {
                Some(SyntaxKind::TRUE_KW) => return "false".to_owned(),
                Some(SyntaxKind::FALSE_KW) => return "true".to_owned(),
                _ => {}
            },
            ast::Expr::BinaryExpr(binary) => {
                let flipped = super::refactor::flipped_comparison(sema, source, binary);
                if let (Some(op), Some(lhs), Some(rhs)) = (flipped, binary.lhs(), binary.rhs()) {
                    return format!(
                        "{} {op} {}",
                        self.edited(lhs.syntax().text_range()),
                        self.edited(rhs.syntax().text_range())
                    );
                }
            }
            _ => {}
        }
        let text = self.edited(range);
        if super::refactor::is_atomic(expr) {
            format!("!{text}")
        } else {
            format!("!({text})")
        }
    }
}

fn is_bang(unary: &ast::UnaryExpr) -> bool {
    unary
        .op_token()
        .is_some_and(|t| t.kind() == SyntaxKind::BANG)
}

fn skip_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::ParenExpr(paren) = &expr {
        match paren.expr() {
            Some(inner) => expr = inner,
            None => break,
        }
    }
    expr
}

fn method_ref_problem(node: &SyntaxNode) -> RefactorProblem {
    error(base_db::tr!(
        "方法引用 `{}` 不能改写",
        "The method reference `{}` cannot be rewritten",
        node.text()
    ))
}

/// 属于 `owner` 自己（不在 lambda、匿名类、局部类里）的 `return` 的值。
fn returned(body: &SyntaxNode, owner: &SyntaxNode) -> impl Iterator<Item = TextRange> {
    let owner = owner.clone();
    body.descendants()
        .filter_map(ast::ReturnStmt::cast)
        .filter(move |ret| {
            let nearest = ret.syntax().ancestors().find(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                )
            });
            nearest.as_ref() == Some(&owner)
        })
        .filter_map(|ret| Some(ret.expr()?.syntax().text_range()))
}

struct Inverter<'a> {
    db: &'a dyn Db,
    new_name: String,
    /// semadex: a `Boolean`, which must never be `null`
    boxed: bool,
    files: FxHashMap<FileId, FileEdits>,
    /// 要取反的值：赋给符号的值、初始化式、返回值、实参
    values: Vec<(FileId, TextRange)>,
    /// 读到符号的表达式
    uses: Vec<(FileId, ast::Expr)>,
    problems: Vec<RefactorProblem>,
}

impl Inverter<'_> {
    /// semadex: renames what is declared at `position` and turns its uses around.
    fn rename(
        &mut self,
        position: FilePosition,
        new_name: &str,
    ) -> Result<(), Vec<RefactorProblem>> {
        let renamed = rename::rename(self.db, position, new_name).map_err(|m| vec![error(m)])?;
        self.new_name = new_name.to_owned();
        for (file_id, edits) in &renamed.edits {
            for edit in edits {
                if edit
                    .new_text
                    .strip_suffix(new_name)
                    .is_some_and(|qualifier| qualifier.ends_with('.'))
                {
                    self.problems.push(error(base_db::tr!(
                        "已有的 `{new_name}` 会和新名字混淆，换一个名字",
                        "`{new_name}` already names something else where the symbol is used; choose another name"
                    )));
                    continue;
                }
                if edit.new_text != new_name {
                    // Lombok 访问器的调用点改成了别的访问器名
                    self.problems.push(error(base_db::tr!(
                        "暂不支持带有 Lombok 访问器的字段",
                        "Fields with Lombok accessors are not supported"
                    )));
                    continue;
                }
                self.file(*file_id).insert(edit.range, new_name.to_owned());
                self.classify(*file_id, edit.range);
            }
        }
        Ok(())
    }

    /// semadex: what a record's constructor gets for a component, and what an accessor returns
    /// that is written out.
    fn collect_record(&mut self, field: hir::FieldId) {
        let db = self.db;
        let is_static = hir::field_flags(db, field).is_some_and(|flags| flags.is_static());
        let Some(data) = class_data(db, field.class).filter(|d| d.kind == ClassKind::Record) else {
            return;
        };
        if is_static {
            return;
        }
        let components: Vec<hir::FieldId> = (0..data.fields.len() as u32)
            .filter(|&idx| !data.fields[idx as usize].flags.is_static())
            .map(|idx| hir::FieldId {
                class: field.class,
                idx,
            })
            .collect();
        let types: Vec<Ty> = components.iter().map(|&f| hir::field_ty(db, f)).collect();
        let Some(index) = components.iter().position(|f| *f == field) else {
            return;
        };
        let name = Definition::Field(field).name(db);
        for (idx, method) in data.methods.iter().enumerate() {
            let id = hir::MethodId {
                class: field.class,
                idx: idx as u32,
            };
            if method.is_constructor && hir::method_sig(db, id).params == types {
                self.collect_arguments(id, index);
            }
            let is_accessor = !method.is_constructor && method.params.is_empty();
            if is_accessor && Some(method.name.to_string()) == name.as_ref().map(|n| n.to_string())
            {
                self.collect_returns(id);
            }
        }
        for reference in find_references(db, &Definition::Class(field.class)) {
            let root = &self.file(reference.file_id).root;
            let element = root.covering_element(reference.range);
            let pattern = element
                .ancestors()
                .find(|n| n.kind() == SyntaxKind::RECORD_PATTERN);
            if let Some(pattern) = pattern {
                self.problems.push(error(base_db::tr!(
                    "记录模式 `{}` 不能改写",
                    "The record pattern `{}` cannot be rewritten",
                    pattern.text()
                )));
            }
        }
    }

    /// semadex: the lambdas and method references that implement one of `family`.
    fn functions(&self, family: &[hir::MethodId]) -> Vec<(FileId, ast::Expr)> {
        let db = self.db;
        let in_interface =
            |m: &hir::MethodId| class_data(db, m.class).is_some_and(|data| data.is_interface());
        let mut functions = Vec::new();
        if !family.iter().any(in_interface) {
            return functions;
        }
        let sema = Semantics::new(db);
        for (_, source) in base_db::workspace(db).files(db).workspace_files() {
            db.unwind_if_revision_cancelled();
            let text = source.text(db);
            if !text.contains("->") && !text.contains("::") {
                continue;
            }
            let platform = hir::Platform::of_file(db, source);
            let root = base_db::parse(db, source).syntax_node();
            for expr in root.descendants().filter_map(ast::Expr::cast) {
                if !matches!(expr, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                    continue;
                }
                let method = sema
                    .type_of_expr(source, &expr)
                    .and_then(|ty| hir::functional_method(db, platform, &ty));
                if method.is_some_and(|method| family.contains(&method.id)) {
                    functions.push((source.file_id(db), expr));
                }
            }
        }
        functions
    }

    fn refuse_functions(&mut self, family: &[hir::MethodId]) {
        for (_, function) in self.functions(family) {
            self.problems.push(error(base_db::tr!(
                "实现这个方法的 `{}` 不能改写",
                "`{}` implements the method and cannot be rewritten",
                function.syntax().text()
            )));
        }
    }

    /// semadex: what the lambdas return that implement one of `family`.
    fn collect_function_results(&mut self, family: &[hir::MethodId]) {
        for (file_id, function) in self.functions(family) {
            let ast::Expr::LambdaExpr(lambda) = &function else {
                self.problems.push(method_ref_problem(function.syntax()));
                continue;
            };
            let value = lambda
                .syntax()
                .children()
                .filter_map(ast::Expr::cast)
                .last();
            let block = lambda.syntax().children().find_map(ast::Block::cast);
            match (value, block) {
                (_, Some(block)) => {
                    let values = returned(block.syntax(), lambda.syntax());
                    self.values.extend(values.map(|range| (file_id, range)));
                }
                (Some(value), None) => {
                    self.values.push((file_id, value.syntax().text_range()));
                }
                (None, None) => {}
            }
        }
    }

    /// semadex: a use of a `Boolean` that `!x` can't stand for.
    fn needs_object(&self, file_id: FileId, usage: &ast::Expr) -> bool {
        let mut outer = usage.syntax().clone();
        let parent = loop {
            match outer.parent() {
                Some(parent) if parent.kind() == SyntaxKind::PAREN_EXPR => outer = parent,
                Some(parent) => break parent,
                None => return false,
            }
        };
        match parent.kind() {
            SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL | SyntaxKind::METHOD_REF => true,
            SyntaxKind::SYNCHRONIZED_STMT | SyntaxKind::INSTANCEOF_EXPR => true,
            SyntaxKind::BINARY_EXPR => {
                let Some(source) = base_db::source_file(self.db, file_id) else {
                    return true;
                };
                let sema = Semantics::new(self.db);
                parent
                    .children()
                    .filter_map(ast::Expr::cast)
                    .filter(|operand| *operand.syntax() != outer)
                    .any(|operand| sema.type_of_expr(source, &operand) != Some(Ty::BOOLEAN))
                    && ast::BinaryExpr::cast(parent).is_some_and(|binary| {
                        let op = binary.op_token().map(|t| t.kind());
                        matches!(op, Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ))
                    })
            }
            _ => false,
        }
    }

    fn file(&mut self, file_id: FileId) -> &mut FileEdits {
        let db = self.db;
        self.files.entry(file_id).or_insert_with(|| {
            let source = base_db::source_file(db, file_id).expect("edited file exists");
            FileEdits {
                root: base_db::parse(db, source).syntax_node(),
                text: source.text(db).to_string(),
                edits: Vec::new(),
                reads: FxHashMap::default(),
            }
        })
    }

    /// 改名的位置是声明还是用法：声明处的初始化式要取反，用法分成读和写。
    fn classify(&mut self, file_id: FileId, range: TextRange) {
        let node = self
            .file(file_id)
            .node(range)
            .filter(|n| matches!(n.kind(), SyntaxKind::NAME | SyntaxKind::NAME_REF));
        // 文档注释里的提及只改名
        let Some((node, parent)) = node.and_then(|n| Some((n.clone(), n.parent()?))) else {
            return;
        };
        if node.kind() == SyntaxKind::NAME {
            if let Some(declarator) = ast::VariableDeclarator::cast(parent) {
                // semadex: a final field gets its value somewhere else.
                let field = declarator.syntax().parent().and_then(ast::FieldDecl::cast);
                let in_field = field.is_some_and(|field| {
                    let modifiers = field.modifier_list();
                    !modifiers.is_some_and(|m| m.has(SyntaxKind::FINAL_KW))
                });
                match declarator.initializer() {
                    Some(init) => self.values.push((file_id, init.syntax().text_range())),
                    // 字段的默认值是 false，反过来要显式写成 true；局部变量一定先赋值才读
                    None if in_field => {
                        let text = format!("{} = true", self.new_name);
                        self.file(file_id).insert(range, text);
                    }
                    None => {}
                }
            }
            return;
        }
        let usage = match parent.kind() {
            SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL => parent,
            SyntaxKind::METHOD_REF => {
                self.problems.push(method_ref_problem(&parent));
                return;
            }
            _ => return,
        };
        let Some(usage) = ast::Expr::cast(usage) else {
            return;
        };
        if let Some(assign) = usage.syntax().parent().and_then(ast::AssignExpr::cast) {
            if assign
                .lhs()
                .is_some_and(|lhs| lhs.syntax() == usage.syntax())
            {
                self.write(file_id, &assign);
                return;
            }
        }
        // semadex: a result that nobody takes stays as it is.
        if self.is_dropped(file_id, &usage) {
            return;
        }
        if self.boxed && self.needs_object(file_id, &usage) {
            self.problems.push(error(base_db::tr!(
                "`{}` 要用到 `Boolean` 对象，不能改写",
                "`{}` needs the `Boolean` and cannot be rewritten",
                usage
                    .syntax()
                    .parent()
                    .unwrap_or(usage.syntax().clone())
                    .text()
            )));
            return;
        }
        self.uses.push((file_id, usage));
    }

    fn is_dropped(&self, file_id: FileId, usage: &ast::Expr) -> bool {
        let Some(parent) = usage.syntax().parent() else {
            return false;
        };
        match parent.kind() {
            SyntaxKind::EXPR_STMT | SyntaxKind::FOR_INIT | SyntaxKind::FOR_UPDATE => true,
            SyntaxKind::LAMBDA_EXPR => {
                let file = base_db::source_file(self.db, file_id);
                let lambda = ast::LambdaExpr::cast(parent).map(ast::Expr::LambdaExpr);
                file.zip(lambda)
                    .and_then(|(file, lambda)| {
                        let ty = hir::Semantics::new(self.db).type_of_expr(file, &lambda)?;
                        let platform = hir::Platform::of_file(self.db, file);
                        hir::functional_method(self.db, platform, &ty)
                    })
                    .is_some_and(|method| hir::method_sig(self.db, method.id).ret == Ty::Void)
            }
            _ => false,
        }
    }

    fn write(&mut self, file_id: FileId, assign: &ast::AssignExpr) {
        let op = assign.op_token();
        if op.as_ref().map(|t| t.kind()) != Some(SyntaxKind::EQ) {
            let op = op.map(|t| t.text().to_owned()).unwrap_or_default();
            self.problems.push(error(base_db::tr!(
                "复合赋值 `{op}` 不能改写：`{}`",
                "The compound assignment `{op}` cannot be rewritten: `{}`",
                assign.syntax().text()
            )));
            return;
        }
        // 赋值表达式的值被用到时，取反会改变那里的含义
        let used = !matches!(
            assign.syntax().parent().map(|p| p.kind()),
            Some(SyntaxKind::EXPR_STMT | SyntaxKind::FOR_STMT)
        );
        if used {
            self.problems.push(error(base_db::tr!(
                "赋值 `{}` 的值被用到了，不能改写",
                "The value of the assignment `{}` is used and cannot be rewritten",
                assign.syntax().text()
            )));
            return;
        }
        if let Some(rhs) = assign.rhs() {
            self.values.push((file_id, rhs.syntax().text_range()));
        }
    }

    /// 读：`x` → `!y`，`!x` → `y`。
    fn read(&mut self, file_id: FileId, usage: &ast::Expr) {
        let file = self.file(file_id);
        let range = usage.syntax().text_range();
        let renamed = file.edited(range);
        let mut outer = usage.syntax().clone();
        while let Some(paren) = outer
            .parent()
            .filter(|p| p.kind() == SyntaxKind::PAREN_EXPR)
        {
            outer = paren;
        }
        let negation = outer
            .parent()
            .and_then(ast::UnaryExpr::cast)
            .filter(is_bang);
        match negation {
            Some(unary) => file.insert(unary.syntax().text_range(), renamed.clone()),
            None => file.insert(range, format!("!{renamed}")),
        }
        file.reads.insert(range, renamed);
    }

    /// 方法体里属于它自己（不在 lambda、匿名类、局部类里）的 `return` 的值。
    fn collect_returns(&mut self, method: hir::MethodId) {
        let Some(source) = Definition::Method(method).source(self.db) else {
            return;
        };
        let file_id = source.file.file_id(self.db);
        let Some(decl) = self
            .file(file_id)
            .node(source.full_range)
            .and_then(ast::MethodDecl::cast)
        else {
            return;
        };
        let Some(body) = decl.body() else {
            return;
        };
        let values = returned(body.syntax(), decl.syntax());
        self.values.extend(values.map(|range| (file_id, range)));
    }

    /// 形参：每个调用点上对应位置的实参取反。
    fn collect_arguments(&mut self, method: hir::MethodId, index: usize) {
        for reference in find_references(self.db, &Definition::Method(method)) {
            let call = self
                .file(reference.file_id)
                .root
                .covering_element(reference.range)
                .ancestors()
                .find(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                            | SyntaxKind::METHOD_REF
                    )
                });
            let Some(call) = call else {
                continue;
            };
            if call.kind() == SyntaxKind::METHOD_REF {
                self.problems.push(method_ref_problem(&call));
                continue;
            }
            let arg = call
                .children()
                .find_map(ast::ArgList::cast)
                .and_then(|args| args.args().nth(index));
            if let Some(arg) = arg {
                self.values
                    .push((reference.file_id, arg.syntax().text_range()));
            }
        }
    }

    fn finish(mut self) -> Result<SourceChange, RefactorProblem> {
        // 里面的值先算：外面的值取反时要用到里面已经改好的文本
        self.values
            .sort_by_key(|(file_id, range)| (range.len(), *file_id, range.start()));
        self.values.dedup();
        let (db, boxed) = (self.db, self.boxed);
        let sema = Semantics::new(db);
        // semadex: `new Door(true).open()` is read around a value.
        let mut uses = std::mem::take(&mut self.uses);
        uses.sort_by_key(|(_, usage)| usage.syntax().text_range().len());
        let mut uses = uses.into_iter().peekable();
        for (file_id, range) in std::mem::take(&mut self.values) {
            while let Some((file, usage)) =
                uses.next_if(|(_, usage)| usage.syntax().text_range().len() <= range.len())
            {
                self.read(file, &usage);
            }
            let source = base_db::source_file(db, file_id).expect("edited file exists");
            let file = self.file(file_id);
            // 单个名字的表达式和它的 `NameRef` 范围相同，要找的是表达式
            let expr = file
                .root
                .covering_element(range)
                .ancestors()
                .filter(|n| n.text_range() == range)
                .find_map(ast::Expr::cast);
            let Some(expr) = expr else {
                continue;
            };
            // semadex: `!x` fails for a `Boolean` that is `null`.
            let is_constant = matches!(
                expr.syntax().text().to_string().as_str(),
                "Boolean.TRUE" | "Boolean.FALSE"
            );
            let is_own = file.reads.contains_key(&range);
            if boxed && !is_constant && !is_own {
                let ty = sema.type_of_expr(source, &expr);
                if ty != Some(Ty::BOOLEAN) {
                    return Err(error(base_db::tr!(
                        "`{}` 可能是 `null`，不能取反",
                        "`{}` can be `null`, which has no opposite",
                        expr.syntax().text()
                    )));
                }
            }
            let text = file.negated(&sema, source, &expr);
            file.insert(range, text);
        }
        for (file, usage) in uses {
            self.read(file, &usage);
        }
        let mut edits: Vec<(FileId, Vec<TextEdit>)> = self
            .files
            .into_iter()
            .filter(|(_, file)| !file.edits.is_empty())
            .map(|(file_id, file)| {
                let mut edits: Vec<TextEdit> = file
                    .edits
                    .into_iter()
                    .map(|(range, text)| TextEdit::replace(range, text))
                    .collect();
                edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
                (file_id, edits)
            })
            .collect();
        edits.sort_by_key(|(file_id, _)| *file_id);
        Ok(SourceChange {
            edits,
            file_renames: Vec::new(),
            file_creates: Vec::new(),
        })
    }
}
