//! semadex: a checked exception that a signature gets or loses also changes who calls it.
//!
//! A caller that doesn't catch a new one gets it in its own `throws`, and so do its callers. Where
//! there is no place for it, such as in a lambda, the change is refused and names the place.

use base_db::SourceFile;
use hir::{class_data, Definition, MethodId, Semantics, Ty};
use ide_db::search::find_references;
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use super::{location, throws_edit, throws_of, Refactoring};
use crate::navigation::all_subclasses;

/// What happens to an exception at a place in the code.
enum Fate {
    Caught(ast::CatchClause, SyntaxNode),
    Declared,
    /// By the method or constructor around it, once that says so
    Passed(SyntaxNode),
    Stuck,
}

impl Refactoring<'_> {
    pub(super) fn change_callers_for_exceptions(&mut self) -> Result<(), String> {
        let (Some(old), Some(new)) = (self.old.throws.clone(), self.new.throws.clone()) else {
            return Ok(());
        };
        if old == new {
            return Ok(());
        }
        let resolve = |all: &[String]| -> Vec<(String, Ty)> {
            let types = all.iter().map(|text| (text.clone(), self.exception(text)));
            types
                .filter_map(|(text, ty)| Some((text, ty?)))
                .filter(|(_, ty)| self.is_checked(ty))
                .collect()
        };
        let (old, new) = (resolve(&old), resolve(&new));
        let covered = |by: &[(String, Ty)], ty: &Ty| by.iter().any(|(_, t)| self.is_a(ty, t));
        let added: Vec<_> = new.iter().filter(|(_, ty)| !covered(&old, ty)).collect();
        let lost: Vec<_> = old.iter().filter(|(_, ty)| !covered(&new, ty)).collect();
        for (_, ty) in lost {
            self.refuse_empty_catches(ty)?;
        }
        // Several can go to the same method.
        let mut passed: Vec<(SourceFile, SyntaxNode, Vec<String>)> = Vec::new();
        for (text, ty) in added {
            for (file, decl) in self.callers_that_pass(ty)? {
                self.import_exception(file, &decl, text, ty);
                let known = passed.iter_mut().find(|(f, d, _)| *f == file && *d == decl);
                match known {
                    Some((_, _, all)) => all.push(text.clone()),
                    None => passed.push((file, decl, vec![text.clone()])),
                }
            }
        }
        for (file, decl, exceptions) in passed {
            let mut all = throws_of(&decl).unwrap_or_default();
            all.extend(exceptions);
            if let Some((range, text)) = throws_edit(file.text(self.db), &decl, &all) {
                self.edits.replace(self.db, file, range, text);
            }
        }
        Ok(())
    }

    fn exception(&self, text: &str) -> Option<Ty> {
        let code = format!("class A {{ void a() throws {text} {{}} }}");
        let root = ast::CompilationUnit::parse(&code).syntax_node();
        let clause = root.descendants().find_map(ast::ThrowsClause::cast)?;
        let written = clause.types().next()?;
        let scope = self.sema.type_scope(self.file, &self.decl);
        Some(hir::lower_type_ref(
            self.db,
            &scope,
            &hir::lower_type(&written),
        ))
    }

    fn is_a(&self, ty: &Ty, above: &Ty) -> bool {
        let platform = hir::Platform::of_file(self.db, self.file);
        hir::is_subtype(self.db, platform, ty, above)
    }

    fn is_checked(&self, ty: &Ty) -> bool {
        let platform = hir::Platform::of_file(self.db, self.file);
        let is = |name: &str| {
            let class = hir::lookup_class(self.db, platform, name);
            class.is_some_and(|class| self.is_a(ty, &Ty::class(class)))
        };
        is("java/lang/Throwable") && !is("java/lang/RuntimeException") && !is("java/lang/Error")
    }

    /// Where `ty` goes that is thrown at `node`.
    fn fate(&self, file: SourceFile, node: &SyntaxNode, ty: &Ty) -> Fate {
        let db = self.db;
        let platform = hir::Platform::of_file(db, file);
        let covered = |all: &[Ty]| all.iter().any(|t| self.is_a(ty, t));
        let mut inner = node.clone();
        for outer in node.ancestors().skip(1) {
            if let Some(stmt) = ast::TryStmt::cast(outer.clone()) {
                let is_tried = stmt.body().is_some_and(|body| *body.syntax() == inner)
                    || stmt.resource_list().is_some_and(|r| *r.syntax() == inner);
                let catches = stmt.catch_clauses().filter(|_| is_tried);
                for catch in catches {
                    if self.caught(file, &catch).iter().any(|t| self.is_a(ty, t)) {
                        return Fate::Caught(catch, outer);
                    }
                }
            } else if let Some(lambda) = ast::LambdaExpr::cast(outer.clone()) {
                let expr = ast::Expr::LambdaExpr(lambda);
                let method = self
                    .sema
                    .type_of_expr(file, &expr)
                    .and_then(|ty| hir::functional_method(db, platform, &ty));
                let declared = method.map(|m| hir::method_sig(db, m.id).throws.clone());
                return match declared.is_some_and(|all| covered(&all)) {
                    true => Fate::Declared,
                    false => Fate::Stuck,
                };
            } else if matches!(
                outer.kind(),
                SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL
            ) {
                return match self.method(file, &outer) {
                    Some(method) if covered(&hir::method_sig(db, method).throws) => Fate::Declared,
                    _ => Fate::Passed(outer),
                };
            } else if outer.kind() == SyntaxKind::CLASS_BODY {
                return Fate::Stuck;
            }
            inner = outer;
        }
        Fate::Stuck
    }

    fn method(&self, file: SourceFile, decl: &SyntaxNode) -> Option<MethodId> {
        let sema = Semantics::new(self.db);
        sema.method_of_decl(file, decl)
            .or_else(|| sema.local_class_method(file, decl))
    }

    /// The types that `catch` names.
    fn caught(&self, file: SourceFile, catch: &ast::CatchClause) -> Vec<Ty> {
        let Some(ty) = catch.param().and_then(|param| param.ty()) else {
            return Vec::new();
        };
        let scope = self.sema.type_scope(file, catch.syntax());
        let one = |ty: &ast::Type| hir::lower_type_ref(self.db, &scope, &hir::lower_type(ty));
        match &ty {
            ast::Type::UnionType(union) => {
                let types = union.syntax().children().filter_map(ast::Type::cast);
                types.map(|ty| one(&ty)).collect()
            }
            ty => vec![one(ty)],
        }
    }

    /// The calls of `method`, and what stands for it as a function.
    fn calls(&self, method: MethodId) -> Vec<(SourceFile, SyntaxNode)> {
        let db = self.db;
        let mut calls = Vec::new();
        for reference in find_references(db, &Definition::Method(method)) {
            let Some(file) = base_db::source_file(db, reference.file_id) else {
                continue;
            };
            let root = base_db::parse(db, file).syntax_node();
            let element = root.covering_element(reference.range);
            let call = element.ancestors().take(4).find(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::METHOD_CALL
                        | SyntaxKind::NEW_EXPR
                        | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                        | SyntaxKind::ENUM_CONSTANT
                        | SyntaxKind::METHOD_REF
                )
            });
            calls.extend(call.map(|call| (file, call)));
        }
        calls
    }

    fn stuck(&self, file: SourceFile, node: &SyntaxNode, ty: &Ty) -> String {
        base_db::tr!(
            "{0} 处不能抛出 `{1}`，请先在那里捕获它",
            "{0} can't throw `{1}`: catch it there first",
            location(self.db, file, node.text_range().start()),
            ty.display(self.db)
        )
    }

    /// The methods and constructors that let `ty` through once this one throws it.
    fn callers_that_pass(&self, ty: &Ty) -> Result<Vec<(SourceFile, SyntaxNode)>, String> {
        let db = self.db;
        let mut passing = Vec::new();
        let mut seen: FxHashSet<MethodId> = self.family.iter().copied().collect();
        let mut open: Vec<MethodId> = self.family.clone();
        while let Some(method) = open.pop() {
            db.unwind_if_revision_cancelled();
            self.refuse_implicit_calls(method, ty)?;
            for (file, call) in self.calls(method) {
                if call.kind() == SyntaxKind::METHOD_REF {
                    let platform = hir::Platform::of_file(db, file);
                    let declared = ast::Expr::cast(call.clone())
                        .and_then(|expr| self.sema.type_of_expr(file, &expr))
                        .and_then(|ty| hir::functional_method(db, platform, &ty))
                        .map(|m| hir::method_sig(db, m.id).throws.clone());
                    if !declared.is_some_and(|all| all.iter().any(|t| self.is_a(ty, t))) {
                        return Err(self.stuck(file, &call, ty));
                    }
                    continue;
                }
                let decl = match self.fate(file, &call, ty) {
                    Fate::Caught(..) | Fate::Declared => continue,
                    Fate::Stuck => return Err(self.stuck(file, &call, ty)),
                    Fate::Passed(decl) => decl,
                };
                let caller = self.method(file, &decl);
                let caller = caller.ok_or_else(|| self.stuck(file, &call, ty))?;
                if !seen.insert(caller) {
                    continue;
                }
                passing.push((file, decl));
                open.push(caller);
                // What it overrides must allow it.
                let mut above = vec![caller];
                while let Some(below) = above.pop() {
                    for overridden in ide_db::overrides::overridden_methods(db, below).methods {
                        let upper = overridden.method;
                        let sig = hir::method_sig(db, upper);
                        let allows = sig.throws.iter().any(|t| self.is_a(ty, t));
                        if allows || seen.contains(&upper) {
                            continue;
                        }
                        let source = Definition::Method(upper)
                            .source(db)
                            .filter(|source| !ide_db::search::is_library_file(db, source.file));
                        let source = source.ok_or_else(|| self.stuck(file, &call, ty))?;
                        let root = base_db::parse(db, source.file).syntax_node();
                        let decl = super::covering_decl(&root, source.full_range)
                            .ok_or_else(|| self.stuck(file, &call, ty))?;
                        seen.insert(upper);
                        passing.push((source.file, decl));
                        open.push(upper);
                        above.push(upper);
                    }
                }
            }
        }
        Ok(passing)
    }

    /// Constructors that call `method`, a constructor, without saying so.
    fn refuse_implicit_calls(&self, method: MethodId, ty: &Ty) -> Result<(), String> {
        let db = self.db;
        let data = class_data(db, method.class);
        let data = data.filter(|d| {
            let method = d.methods.get(method.idx as usize);
            method.is_some_and(|m| m.is_constructor && (m.params.is_empty() || m.is_varargs()))
        });
        if data.is_none() {
            return Ok(());
        }
        for class in all_subclasses(db, method.class) {
            if !hir::direct_supers(db, class).contains(&method.class) {
                continue;
            }
            let Some(source) = Definition::Class(class).source(db) else {
                continue;
            };
            let root = base_db::parse(db, source.file).syntax_node();
            let element = root.covering_element(source.full_range);
            let Some(body) = element
                .ancestors()
                .find_map(ast::TypeDecl::cast)
                .and_then(|decl| decl.body())
            else {
                continue;
            };
            let constructors: Vec<SyntaxNode> = body
                .syntax()
                .children()
                .filter(|n| n.kind() == SyntaxKind::CONSTRUCTOR_DECL)
                .collect();
            let calls = |n: &SyntaxNode| {
                let mut inside = n.descendants();
                inside.any(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
            };
            if constructors.is_empty() {
                return Err(self.stuck(source.file, body.syntax(), ty));
            }
            if let Some(silent) = constructors.iter().find(|n| !calls(n)) {
                return Err(self.stuck(source.file, silent, ty));
            }
        }
        Ok(())
    }

    /// A `catch` of a checked exception that nothing throws any more is an error.
    fn refuse_empty_catches(&self, ty: &Ty) -> Result<(), String> {
        let db = self.db;
        let platform = hir::Platform::of_file(db, self.file);
        let general: Vec<Ty> = ["java/lang/Exception", "java/lang/Throwable"]
            .into_iter()
            .filter_map(|name| Some(Ty::class(hir::lookup_class(db, platform, name)?)))
            .collect();
        let calls: Vec<_> = self.family.iter().flat_map(|m| self.calls(*m)).collect();
        for (file, call) in &calls {
            let file = *file;
            let Fate::Caught(catch, stmt) = self.fate(file, call, ty) else {
                continue;
            };
            let caught = self.caught(file, &catch);
            if caught.iter().any(|t| general.contains(t)) {
                continue;
            }
            let Some(stmt) = ast::TryStmt::cast(stmt) else {
                continue;
            };
            let body = stmt.body().map(|body| body.syntax().clone());
            let resources = stmt.resource_list().map(|r| r.syntax().clone());
            let sites = body.iter().chain(&resources).flat_map(|n| n.descendants());
            let is_ours = |range: TextRange| {
                let mut ours = calls.iter();
                ours.any(|(f, n)| *f == file && n.text_range() == range)
            };
            let mut others = sites
                .filter(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::THROW_STMT
                            | SyntaxKind::RESOURCE
                    )
                })
                .filter(|n| !is_ours(n.text_range()));
            let still = others.any(|site| {
                let thrown = match site.kind() {
                    SyntaxKind::METHOD_CALL | SyntaxKind::NEW_EXPR => self.declared_by(file, &site),
                    // `close()`, or a value that is thrown: not looked at.
                    _ => None,
                };
                thrown.is_none_or(|thrown| {
                    thrown
                        .iter()
                        .any(|t| caught.iter().any(|c| self.is_a(t, c) || self.is_a(c, t)))
                })
            });
            if !still {
                return Err(base_db::tr!(
                    "{0} 处的 `catch` 不再有意义：没有别的代码抛出 `{1}`",
                    "the `catch` at {0} would be an error: nothing else throws `{1}` there",
                    location(db, file, catch.syntax().text_range().start()),
                    ty.display(db)
                ));
            }
        }
        Ok(())
    }

    /// The exceptions that the method called by `call` declares.
    fn declared_by(&self, file: SourceFile, call: &SyntaxNode) -> Option<Vec<Ty>> {
        let method = match ast::MethodCall::cast(call.clone()) {
            Some(call) => match self.sema.classify_name_ref(file, &call.name_ref()?)? {
                Definition::Method(method) => method,
                _ => return None,
            },
            None => {
                let mut names = call.descendants().filter_map(ast::NameRef::cast);
                names.find_map(|name| match self.sema.classify_name_ref(file, &name) {
                    Some(Definition::Method(method)) => Some(method),
                    _ => None,
                })?
            }
        };
        Some(hir::method_sig(self.db, method).throws.clone())
    }

    fn import_exception(&mut self, file: SourceFile, decl: &SyntaxNode, text: &str, ty: &Ty) {
        let Ty::Class(class, _) = ty else {
            return;
        };
        if file == self.file || text.contains('.') {
            return;
        }
        let scope = self.sema.type_scope(file, decl);
        let action = ide_db::imports::import_action(self.db, file, &scope, *class);
        if let ide_db::imports::ImportAction::Add(edit) = action {
            self.edits.imports.push((file.file_id(self.db), edit));
        }
    }
}
