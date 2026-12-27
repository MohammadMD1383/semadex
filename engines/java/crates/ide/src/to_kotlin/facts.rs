//! semadex: what Kotlin wants to know about the declarations of a Java file and Java doesn't say:
//! which of them can be null, which are written again, and who uses them.

use base_db::{Db, SourceFile};
use hir::NullAnnotation;
use hir::{
    ClassId, Definition, GenericOwner, MethodId, Modifiers, Semantics, Ty, TypeParamId, Visibility,
    Wildcard,
};
use ide_db::overrides::overridden_methods;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

/// A declaration of the file, by the place of its name.
pub(super) type Place = TextRange;

pub(super) struct Facts<'a> {
    pub db: &'a dyn Db,
    pub sema: Semantics<'a>,
    pub file: SourceFile,
    pub platform: hir::Platform,
    /// What each name in the file means.
    meanings: FxHashMap<TextRange, Definition>,
    /// The declaration in this file that a name stands for.
    places: FxHashMap<TextRange, Place>,
    /// The names that stand for a declaration.
    pub uses: FxHashMap<Place, Vec<SyntaxNode>>,
    /// Where a declaration gets a value, but for its initializer.
    pub writes: FxHashMap<Place, Vec<SyntaxNode>>,
    /// The declarations with a name.
    names: FxHashMap<Place, SyntaxNode>,
    nullable: FxHashSet<Place>,
    never_null: FxHashSet<Place>,
    /// Arrays with elements that are null at times.
    null_elements: FxHashSet<Place>,
    /// Classes of this file that are `internal` in Kotlin.
    hidden: FxHashSet<ClassId>,
}

/// `(((it)))` without the parentheses.
pub(super) fn bare(expr: &ast::Expr) -> ast::Expr {
    let mut inner = expr.clone();
    while let ast::Expr::ParenExpr(paren) = &inner {
        match paren.expr() {
            Some(it) => inner = it,
            None => break,
        }
    }
    inner
}

pub(super) fn is_null(expr: &ast::Expr) -> bool {
    matches!(bare(expr), ast::Expr::Literal(it) if it.kind() == Some(SyntaxKind::NULL_KW))
}

/// The function, initializer, lambda or class body that `node` is executed with.
fn is_boundary(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::METHOD_DECL
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::INITIALIZER_BLOCK
            | SyntaxKind::FIELD_DECL
            | SyntaxKind::CLASS_BODY
    )
}

pub(super) fn is_loop(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::FOREACH_STMT
    )
}

/// Whether control can come out at the end of a statement; unsure counts as yes.
pub(super) fn can_complete(stmt: &ast::Stmt) -> bool {
    match stmt {
        ast::Stmt::BreakStmt(_) | ast::Stmt::ContinueStmt(_) | ast::Stmt::YieldStmt(_) => false,
        ast::Stmt::Block(block) => block.statements().all(|it| can_complete(&it)),
        ast::Stmt::IfStmt(it) => match (it.then_branch(), it.else_branch()) {
            (Some(then), Some(other)) => can_complete(&then) || can_complete(&other),
            _ => true,
        },
        ast::Stmt::TryStmt(it) => {
            let ends = |block: Option<ast::Block>| {
                block.is_some_and(|block| !can_complete(&ast::Stmt::Block(block)))
            };
            if it.finally_clause().is_some_and(|it| ends(it.body())) {
                return false;
            }
            !(ends(it.body()) && it.catch_clauses().all(|it| ends(it.body())))
        }
        ast::Stmt::SynchronizedStmt(it) => it
            .body()
            .is_none_or(|block| can_complete(&ast::Stmt::Block(block))),
        other => hir::can_complete_normally(other).unwrap_or(true),
    }
}

fn name_place(facts: &Facts<'_>, call: &ast::MethodCall) -> Option<Place> {
    facts.place(&call.name_ref()?)
}

impl<'a> Facts<'a> {
    pub fn new(db: &'a dyn Db, file: SourceFile, root: &SyntaxNode) -> Facts<'a> {
        let mut facts = Facts {
            db,
            sema: Semantics::new(db),
            file,
            platform: hir::Platform::of_file(db, file),
            meanings: FxHashMap::default(),
            places: FxHashMap::default(),
            uses: FxHashMap::default(),
            writes: FxHashMap::default(),
            names: FxHashMap::default(),
            nullable: FxHashSet::default(),
            never_null: FxHashSet::default(),
            null_elements: FxHashSet::default(),
            hidden: FxHashSet::default(),
        };
        facts.collect_names(root);
        facts.collect_writes(root);
        facts.collect_annotations(root);
        facts.collect_defaults(root);
        facts.collect_boxed(root);
        facts.find_nullable(root);
        facts.find_hidden(root);
        facts
    }

    fn collect_names(&mut self, root: &SyntaxNode) {
        for name in root.descendants().filter_map(ast::Name::cast) {
            self.names
                .insert(name.syntax().text_range(), name.syntax().clone());
        }
        for name in root.descendants().filter_map(ast::NameRef::cast) {
            let range = name.syntax().text_range();
            let Some(meaning) = self.sema.classify_name_ref(self.file, &name) else {
                continue;
            };
            let source = meaning.source(self.db);
            if let Some(source) = source.filter(|it| it.file == self.file) {
                self.places.insert(range, source.focus_range);
                let uses = self.uses.entry(source.focus_range).or_default();
                uses.push(name.syntax().clone());
            }
            self.meanings.insert(range, meaning);
        }
    }

    fn collect_writes(&mut self, root: &SyntaxNode) {
        for node in root.descendants() {
            let target = match node.kind() {
                SyntaxKind::ASSIGN_EXPR => {
                    ast::AssignExpr::cast(node.clone()).and_then(|it| it.lhs())
                }
                SyntaxKind::POSTFIX_EXPR => {
                    ast::PostfixExpr::cast(node.clone()).and_then(|it| it.operand())
                }
                SyntaxKind::UNARY_EXPR => ast::UnaryExpr::cast(node.clone())
                    .filter(|it| {
                        it.op_token().is_some_and(|op| {
                            matches!(op.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
                        })
                    })
                    .and_then(|it| it.operand()),
                _ => None,
            };
            if let Some(place) = target.and_then(|it| self.place_of(&it)) {
                self.writes.entry(place).or_default().push(node);
            }
        }
    }

    fn collect_annotations(&mut self, root: &SyntaxNode) {
        for name in root.descendants().filter_map(ast::Name::cast) {
            let range = name.syntax().text_range();
            let Some(parent) = name.syntax().parent() else {
                continue;
            };
            let holder = match parent.kind() {
                SyntaxKind::VARIABLE_DECLARATOR => parent.parent(),
                SyntaxKind::METHOD_DECL | SyntaxKind::PARAM => Some(parent),
                _ => None,
            };
            let Some(holder) = holder else { continue };
            let modifiers = holder.children().find_map(ast::ModifierList::cast);
            let of_type = holder.children().find_map(ast::Type::cast);
            let on_type = of_type.iter().flat_map(|it| {
                it.syntax()
                    .children()
                    .filter_map(ast::Annotation::cast)
                    .collect::<Vec<_>>()
            });
            let names: Vec<String> = modifiers
                .iter()
                .flat_map(|it| it.annotations())
                .chain(on_type)
                .filter_map(|it| it.name())
                .map(|it| it.text())
                .collect();
            match NullAnnotation::of(names.iter().map(String::as_str)) {
                NullAnnotation::Nullable => _ = self.nullable.insert(range),
                NullAnnotation::NotNull => _ = self.never_null.insert(range),
                NullAnnotation::Unknown => {}
            }
        }
    }

    /// `Integer` and not `int` in what others see: that is for null, and `Int` would be `int` for
    /// them. A parameter of the type `Object` takes null as well.
    fn collect_boxed(&mut self, root: &SyntaxNode) {
        for name in root.descendants().filter_map(ast::Name::cast) {
            let place = name.syntax().text_range();
            let Some(parent) = name.syntax().parent() else {
                continue;
            };
            let holder = match parent.kind() {
                SyntaxKind::VARIABLE_DECLARATOR => parent
                    .parent()
                    .filter(|it| it.kind() == SyntaxKind::FIELD_DECL),
                SyntaxKind::METHOD_DECL => Some(parent),
                SyntaxKind::PARAM => {
                    let of_lambda = parent
                        .parent()
                        .and_then(|it| it.parent())
                        .is_none_or(|it| it.kind() == SyntaxKind::LAMBDA_EXPR);
                    (!of_lambda
                        && parent
                            .parent()
                            .is_some_and(|it| it.kind() == SyntaxKind::PARAM_LIST))
                    .then_some(parent)
                }
                _ => None,
            };
            let Some(holder) = holder else { continue };
            let modifiers = holder.children().find_map(ast::ModifierList::cast);
            let has = |kind| modifiers.as_ref().is_some_and(|it| it.has(kind));
            let is_value = has(SyntaxKind::FINAL_KW) && holder.kind() == SyntaxKind::FIELD_DECL;
            let owner = holder.parent().and_then(|it| it.parent());
            let of_private = holder.kind() == SyntaxKind::PARAM
                && owner
                    .and_then(|it| it.children().find_map(ast::ModifierList::cast))
                    .is_some_and(|it| it.has(SyntaxKind::PRIVATE_KW));
            if has(SyntaxKind::PRIVATE_KW) || is_value || of_private {
                continue;
            }
            let is_boxed = self
                .declared_type(place)
                .and_then(|it| it.as_class())
                .is_some_and(|it| {
                    let name = it.binary_name(self.db);
                    hir::PrimitiveType::from_boxed_class(&name).is_some()
                        || name == "java/lang/Object" && holder.kind() == SyntaxKind::PARAM
                });
            if is_boxed && !self.never_null.contains(&place) {
                self.nullable.insert(place);
            }
        }
    }

    /// In code that marks what can be null, all else isn't.
    fn collect_defaults(&mut self, root: &SyntaxNode) {
        for declaration in root.descendants().filter_map(ast::TypeDecl::cast) {
            let class = self.sema.class_of_decl(self.file, &declaration);
            let is_marked = class.is_some_and(|it| ide_diagnostics::is_null_marked(self.db, it));
            let Some(body) = declaration.body().filter(|_| is_marked) else {
                continue;
            };
            for member in body.members() {
                let field = match member {
                    ast::Member::FieldDecl(it) => it,
                    ast::Member::MethodDecl(it) => {
                        self.take_defaults(it.name(), it.param_list());
                        continue;
                    }
                    ast::Member::ConstructorDecl(it) => {
                        self.take_defaults(it.name(), it.param_list());
                        continue;
                    }
                    _ => continue,
                };
                for name in field.declarators().filter_map(|it| it.name()) {
                    let place = name.syntax().text_range();
                    // Wrong annotations are a warning in Java.
                    let is_checked = self.is_set_to_null(place) || self.is_compared(place);
                    if !self.nullable.contains(&place) && !is_checked {
                        self.never_null.insert(place);
                    }
                }
            }
        }
    }

    fn take_defaults(&mut self, name: Option<ast::Name>, params: Option<ast::ParamList>) {
        let Some(name) = name else { return };
        let Some(Definition::Method(id)) = self.sema.classify_name(self.file, &name) else {
            return;
        };
        let (result, of_params) = ide_diagnostics::method_nullness(self.db, id);
        let names = params
            .iter()
            .flat_map(|it| it.params())
            .filter_map(|it| it.name());
        let places = std::iter::once(name.clone()).chain(names);
        let known = std::iter::once(result).chain(of_params);
        for (name, known) in places.zip(known) {
            let place = name.syntax().text_range();
            match known {
                NullAnnotation::NotNull => _ = self.never_null.insert(place),
                NullAnnotation::Nullable => _ = self.nullable.insert(place),
                NullAnnotation::Unknown => {}
            }
        }
    }

    fn is_compared(&self, place: Place) -> bool {
        self.uses.get(&place).is_some_and(|uses| {
            uses.iter().any(|name| {
                let binary = name
                    .ancestors()
                    .take(4)
                    .find_map(ast::BinaryExpr::cast)
                    .filter(|it| matches!(it.op_kind(), Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ)));
                binary.is_some_and(|it| {
                    let sides = (it.lhs(), it.rhs());
                    let (Some(lhs), Some(rhs)) = sides else {
                        return false;
                    };
                    is_null(&lhs) && self.place_of(&rhs) == Some(place)
                        || is_null(&rhs) && self.place_of(&lhs) == Some(place)
                })
            })
        })
    }

    fn is_set_to_null(&self, field: Place) -> bool {
        let writes = self.writes.get(&field).map_or(&[][..], Vec::as_slice);
        let first = self
            .declaration(field)
            .and_then(ast::VariableDeclarator::cast)
            .and_then(|it| it.initializer());
        let mut values = writes
            .iter()
            .filter_map(|it| ast::AssignExpr::cast(it.clone())?.rhs())
            .chain(first);
        values.any(|it| is_null(&it))
    }

    /// A class that only its package sees is `internal`. One inside of another class stays visible,
    /// unless it mentions such a class.
    fn find_hidden(&mut self, root: &SyntaxNode) {
        let mut open: Vec<(ClassId, ast::TypeDecl)> = Vec::new();
        for declaration in root.descendants().filter_map(ast::TypeDecl::cast) {
            let Some(class) = self.sema.class_of_decl(self.file, &declaration) else {
                continue;
            };
            let flags = hir::class_header(self.db, class).map(|it| it.flags);
            if flags.is_none_or(|it| it.visibility() != Visibility::Package) {
                continue;
            }
            if hir::outer_class(self.db, class).is_none() {
                self.hidden.insert(class);
            } else {
                open.push((class, declaration));
            }
        }
        loop {
            let before = open.len();
            open.retain(|(class, declaration)| {
                let types = declaration
                    .syntax()
                    .descendants()
                    .filter_map(ast::Type::cast);
                let is_hidden = types
                    .filter(|it| {
                        let holder = it
                            .syntax()
                            .ancestors()
                            .find(|it| is_boundary(it.kind()) || it.kind() == SyntaxKind::BLOCK);
                        holder.is_none_or(|it| it.kind() != SyntaxKind::BLOCK)
                    })
                    .any(|it| self.mentions_hidden(&self.sema.resolve_type(self.file, &it)));
                if is_hidden {
                    self.hidden.insert(*class);
                }
                !is_hidden
            });
            if open.len() == before {
                return;
            }
        }
    }

    /// Whether Kotlin counts a class among those that not everyone sees.
    pub fn is_hidden(&self, class: ClassId) -> bool {
        if hir::class_source_file(self.db, class) == Some(self.file) {
            return self.hidden.contains(&class)
                || hir::outer_class(self.db, class).is_some_and(|it| self.is_hidden(it));
        }
        let flags = hir::class_header(self.db, class).map(|it| it.flags);
        flags.is_some_and(|it| it.visibility() == Visibility::Package)
            || hir::outer_class(self.db, class).is_some_and(|it| self.is_hidden(it))
    }

    pub fn mentions_hidden(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class, args) => {
                self.is_hidden(*class) || args.iter().any(|it| self.mentions_hidden(it))
            }
            Ty::Array(element) => self.mentions_hidden(element),
            Ty::Intersection(parts) => parts.iter().any(|it| self.mentions_hidden(it)),
            Ty::Wildcard(Wildcard::Extends(it) | Wildcard::Super(it)) => self.mentions_hidden(it),
            _ => false,
        }
    }

    pub fn meaning(&self, name: &ast::NameRef) -> Option<&Definition> {
        self.meanings.get(&name.syntax().text_range())
    }

    pub fn place(&self, name: &ast::NameRef) -> Option<Place> {
        self.places.get(&name.syntax().text_range()).copied()
    }

    /// The declaration of this file that an expression names.
    pub fn place_of(&self, expr: &ast::Expr) -> Option<Place> {
        match bare(expr) {
            ast::Expr::NameExpr(it) => self.place(&it.name_ref()?),
            ast::Expr::FieldAccess(it) => self.place(&it.name_ref()?),
            _ => None,
        }
    }

    pub fn declaration(&self, place: Place) -> Option<SyntaxNode> {
        self.names.get(&place)?.parent()
    }

    pub fn method_place(&self, method: MethodId) -> Option<Place> {
        let source = Definition::Method(method).source(self.db)?;
        (source.file == self.file && source.focus_range != source.full_range)
            .then_some(source.focus_range)
    }

    pub fn type_of(&self, expr: &ast::Expr) -> Ty {
        self.sema
            .type_of_expr(self.file, expr)
            .unwrap_or(Ty::Unknown)
    }

    pub fn is_written(&self, place: Place) -> bool {
        self.writes.get(&place).is_some_and(|it| !it.is_empty())
    }

    /// The method that a call calls.
    pub fn called(&self, call: &SyntaxNode) -> Option<MethodId> {
        let args = call.children().find_map(ast::ArgList::cast)?;
        let body = self.sema.body_of(self.file, call)?;
        let result = self.sema.infer(body);
        result.call_info(args.syntax().text_range())?.chosen
    }

    /// The parameters of a method of this file.
    pub fn parameters(&self, method: MethodId) -> Vec<Place> {
        let Some(declaration) = self
            .method_place(method)
            .and_then(|it| self.declaration(it))
        else {
            return Vec::new();
        };
        let list = declaration.children().find_map(ast::ParamList::cast);
        list.iter()
            .flat_map(|it| it.params())
            .filter_map(|it| it.name())
            .map(|it| it.syntax().text_range())
            .collect()
    }

    /// Whether annotations promise that a declaration isn't null.
    pub fn is_never_null(&self, place: Place) -> bool {
        self.never_null.contains(&place)
    }

    pub fn is_nullable(&self, place: Place) -> bool {
        self.nullable.contains(&place)
    }

    pub fn has_null_elements(&self, place: Place) -> bool {
        self.null_elements.contains(&place)
    }

    /// `T` without a bound can be null in Kotlin.
    pub fn is_unbounded(&self, ty: &Ty) -> bool {
        match ty {
            Ty::TypeParam(param) if self.is_of_marked(*param) => false,
            Ty::TypeParam(param) => hir::type_param_bounds(self.db, *param).iter().all(|bound| {
                bound
                    .as_class()
                    .is_some_and(|it| it.binary_name(self.db) == "java/lang/Object")
                    || self.is_unbounded(bound)
            }),
            _ => false,
        }
    }

    fn is_of_marked(&self, param: TypeParamId) -> bool {
        let class = match param.owner {
            GenericOwner::Class(class) => class,
            GenericOwner::Method(method) => method.class,
        };
        ide_diagnostics::is_null_marked(self.db, class)
    }

    fn find_nullable(&mut self, root: &SyntaxNode) {
        self.compared_with_null(root);
        self.without_a_value(root);
        let same = self.overriding(root);
        loop {
            let before = (self.nullable.len(), self.null_elements.len());
            self.follow_values(root);
            for (one, other) in &same {
                for set in [&mut self.nullable, &mut self.null_elements] {
                    if set.contains(one) || set.contains(other) {
                        set.insert(*one);
                        set.insert(*other);
                    }
                }
            }
            let never_null = &self.never_null;
            self.nullable.retain(|it| !never_null.contains(it));
            if before == (self.nullable.len(), self.null_elements.len()) {
                break;
            }
        }
    }

    fn compared_with_null(&mut self, root: &SyntaxNode) {
        for binary in root.descendants().filter_map(ast::BinaryExpr::cast) {
            if !matches!(binary.op_kind(), Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ)) {
                continue;
            }
            let (Some(lhs), Some(rhs)) = (binary.lhs(), binary.rhs()) else {
                continue;
            };
            let value = match (is_null(&lhs), is_null(&rhs)) {
                (true, false) => rhs,
                (false, true) => lhs,
                _ => continue,
            };
            match bare(&value) {
                ast::Expr::AssignExpr(it) => {
                    let place = it.lhs().and_then(|it| self.place_of(&it));
                    self.nullable.extend(place);
                }
                ast::Expr::MethodCall(it) => {
                    let place = it.name_ref().and_then(|it| self.place(&it));
                    self.nullable.extend(place);
                }
                ast::Expr::ArrayAccess(it) => {
                    let place = it.array().and_then(|it| self.place_of(&it));
                    self.null_elements.extend(place);
                }
                other => self.nullable.extend(self.place_of(&other)),
            }
        }
    }

    /// Fields that nothing gives a value before the constructor ends.
    fn without_a_value(&mut self, root: &SyntaxNode) {
        for field in root.descendants().filter_map(ast::FieldDecl::cast) {
            let is_reference = !matches!(field.ty(), Some(ast::Type::PrimitiveType(_)));
            if !is_reference {
                continue;
            }
            for declarator in field.declarators() {
                let Some(name) = declarator.name() else {
                    continue;
                };
                let place = name.syntax().text_range();
                if declarator.initializer().is_none() && !self.is_set_at_the_start(place) {
                    self.nullable.insert(place);
                }
            }
        }
    }

    /// Whether each constructor (or a static initializer) assigns a field for certain, outside of
    /// any condition.
    pub fn is_set_at_the_start(&self, field: Place) -> bool {
        let Some(declarator) = self.declaration(field) else {
            return false;
        };
        let Some(body) = declarator.ancestors().find_map(ast::ClassBody::cast) else {
            return false;
        };
        let holder = declarator.parent();
        let modifiers = holder.and_then(|it| it.children().find_map(ast::ModifierList::cast));
        let is_static = modifiers
            .as_ref()
            .is_some_and(|it| it.has(SyntaxKind::STATIC_KW));
        // Java has checked it for a final field.
        if modifiers.is_some_and(|it| it.has(SyntaxKind::FINAL_KW)) {
            return true;
        }
        let sets = |block: Option<ast::Block>| {
            block.is_some_and(|block| {
                block.statements().any(|stmt| {
                    let ast::Stmt::ExprStmt(stmt) = stmt else {
                        return false;
                    };
                    let mut value = stmt.expr();
                    while let Some(ast::Expr::AssignExpr(it)) = value {
                        if it.lhs().and_then(|it| self.place_of(&it)) == Some(field) {
                            return true;
                        }
                        value = it.rhs();
                    }
                    false
                })
            })
        };
        let mut constructors = Vec::new();
        for member in body.members() {
            match member {
                ast::Member::InitializerBlock(it) if it.is_static() == is_static => {
                    if sets(it.body()) {
                        return true;
                    }
                }
                ast::Member::ConstructorDecl(it) => constructors.push(it),
                _ => {}
            }
        }
        constructors.retain(|it| super::declarations::delegates_to_this(it).is_none());
        !is_static && !constructors.is_empty() && constructors.iter().all(|it| sets(it.body()))
    }

    /// Results and parameters that have one type, because one method overrides the other.
    fn overriding(&mut self, root: &SyntaxNode) -> Vec<(Place, Place)> {
        let mut same = Vec::new();
        let methods: Vec<ast::MethodDecl> = root
            .descendants()
            .filter_map(ast::MethodDecl::cast)
            .collect();
        for method in methods {
            let Some(name) = method.name() else { continue };
            let Some(Definition::Method(id)) = self.sema.classify_name(self.file, &name) else {
                continue;
            };
            let own = self.parameters(id);
            for overridden in overridden_methods(self.db, id).methods {
                let other = overridden.method;
                let class = other.class.binary_name(self.db);
                if class == "java/lang/Object" && name.text() == "equals" {
                    self.nullable.extend(own.iter().copied());
                    for it in &own {
                        self.never_null.remove(it);
                    }
                    continue;
                } else if super::library::kotlin_class(&class).is_some() {
                    self.never_null.extend(own.iter().copied());
                    if !super::library::gives_null(&class, &name.text(), own.len()) {
                        self.never_null.insert(name.syntax().text_range());
                    }
                }
                match self.method_place(other) {
                    Some(place) => {
                        same.push((name.syntax().text_range(), place));
                        let others = self.parameters(other);
                        same.extend(own.iter().copied().zip(others));
                    }
                    None => {
                        let (result, params) = ide_diagnostics::method_nullness(self.db, other);
                        if result == NullAnnotation::NotNull {
                            self.never_null.insert(name.syntax().text_range());
                        }
                        for (param, known) in own.iter().zip(params) {
                            match known {
                                NullAnnotation::Nullable => _ = self.nullable.insert(*param),
                                NullAnnotation::NotNull => _ = self.never_null.insert(*param),
                                NullAnnotation::Unknown => {}
                            }
                        }
                    }
                }
            }
        }
        same
    }

    fn give(&mut self, to: Place, value: &ast::Expr) {
        let is_loose = self.is_unbounded(&self.type_of(value)) && !self.has_that_type(to, value);
        if !self.never_null.contains(&to) && (is_loose || self.is_null_at_times(value, false)) {
            self.nullable.insert(to);
        }
        for from in self.sources_of_elements(value) {
            if self.null_elements.contains(&from) {
                self.null_elements.insert(to);
            } else if self.null_elements.contains(&to) {
                self.null_elements.insert(from);
            }
        }
    }

    /// The declarations whose elements a value has.
    fn sources_of_elements(&self, value: &ast::Expr) -> Vec<Place> {
        match bare(value) {
            ast::Expr::ConditionalExpr(it) => [it.then_expr(), it.else_expr()]
                .into_iter()
                .flatten()
                .flat_map(|it| self.sources_of_elements(&it))
                .collect(),
            ast::Expr::MethodCall(it) => {
                let name = it.name_ref().map(|it| it.text());
                match name.as_deref() {
                    Some("clone" | "toArray" | "subList") => {
                        let receiver = it.receiver();
                        receiver
                            .and_then(|it| self.place_of(&it))
                            .into_iter()
                            .collect()
                    }
                    Some("copyOf" | "copyOfRange" | "asList") => {
                        let first = it.arg_list().and_then(|it| it.args().next());
                        first
                            .and_then(|it| self.place_of(&it))
                            .into_iter()
                            .collect()
                    }
                    _ => name_place(self, &it).into_iter().collect(),
                }
            }
            other => self.place_of(&other).into_iter().collect(),
        }
    }

    fn has_that_type(&self, declaration: Place, value: &ast::Expr) -> bool {
        self.declared_type(declaration).is_none_or(|ty| {
            ty == self.type_of(value) || matches!(ty, Ty::Unknown | Ty::TypeParam(_))
        })
    }

    /// The type that a declaration is written with.
    pub fn declared_type(&self, place: Place) -> Option<Ty> {
        let declaration = self.declaration(place)?;
        let holder = match declaration.kind() {
            SyntaxKind::VARIABLE_DECLARATOR => declaration.parent()?,
            _ => declaration,
        };
        let ty = holder.children().find_map(ast::Type::cast)?;
        Some(self.sema.resolve_type(self.file, &ty))
    }

    fn follow_values(&mut self, root: &SyntaxNode) {
        for node in root.descendants() {
            match node.kind() {
                SyntaxKind::VARIABLE_DECLARATOR => {
                    let Some(it) = ast::VariableDeclarator::cast(node) else {
                        continue;
                    };
                    if let (Some(name), Some(value)) = (it.name(), it.initializer()) {
                        self.give(name.syntax().text_range(), &value);
                    }
                }
                SyntaxKind::ASSIGN_EXPR => {
                    let Some(it) = ast::AssignExpr::cast(node) else {
                        continue;
                    };
                    let (Some(to), Some(value)) = (it.lhs(), it.rhs()) else {
                        continue;
                    };
                    if let Some(place) = self.place_of(&to) {
                        if it.op_token().is_some_and(|op| op.kind() == SyntaxKind::EQ) {
                            self.give(place, &value);
                        }
                    }
                    if let ast::Expr::ArrayAccess(access) = bare(&to) {
                        let array = access.array().and_then(|it| self.place_of(&it));
                        if let Some(array) = array.filter(|_| self.is_null_at_times(&value, false))
                        {
                            self.null_elements.insert(array);
                        }
                    }
                }
                SyntaxKind::RETURN_STMT => {
                    let Some(value) = ast::ReturnStmt::cast(node.clone()).and_then(|it| it.expr())
                    else {
                        continue;
                    };
                    let owner = node.ancestors().find(|it| {
                        matches!(it.kind(), SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR)
                    });
                    let method = owner.and_then(ast::MethodDecl::cast);
                    if let Some(name) = method.and_then(|it| it.name()) {
                        self.give(name.syntax().text_range(), &value);
                    }
                }
                SyntaxKind::METHOD_CALL
                | SyntaxKind::NEW_EXPR
                | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                | SyntaxKind::ENUM_CONSTANT => {
                    let Some(list) = node.children().find_map(ast::ArgList::cast) else {
                        continue;
                    };
                    if let Some(call) = ast::MethodCall::cast(node.clone()) {
                        self.put_null(&call);
                    }
                    let target = match node.kind() {
                        SyntaxKind::METHOD_CALL => ast::MethodCall::cast(node.clone())
                            .and_then(|it| it.name_ref())
                            .and_then(|it| match self.meaning(&it) {
                                Some(Definition::Method(method)) => Some(*method),
                                _ => None,
                            }),
                        _ => self.called(&node),
                    };
                    let Some(target) = target else { continue };
                    let params = self.parameters(target);
                    for (idx, arg) in list.args().enumerate() {
                        let Some(param) = params.get(idx).copied() else {
                            break;
                        };
                        self.give(param, &arg);
                    }
                }
                SyntaxKind::FOREACH_STMT => {
                    let Some(it) = ast::ForeachStmt::cast(node) else {
                        continue;
                    };
                    let from = it.iterable().and_then(|it| self.place_of(&it));
                    let name = it
                        .param()
                        .and_then(|it| it.name())
                        .map(|it| it.syntax().text_range());
                    if let (Some(from), Some(name)) = (from, name) {
                        if self.null_elements.contains(&from) && !self.never_null.contains(&name) {
                            self.nullable.insert(name);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// `list.add(null)`: from now on it is a `MutableList<It?>`.
    fn put_null(&mut self, call: &ast::MethodCall) {
        let Some(name) = call.name_ref().map(|it| it.text()) else {
            return;
        };
        if !matches!(
            name.as_str(),
            "add" | "addFirst" | "addLast" | "put" | "putIfAbsent" | "set"
        ) {
            return;
        }
        let Some(value) = call.arg_list().and_then(|it| it.args().last()) else {
            return;
        };
        let Some(receiver) = call.receiver() else {
            return;
        };
        let is_kotlin = self
            .type_of(&receiver)
            .as_class()
            .is_some_and(|it| super::library::is_collection(&it.binary_name(self.db)));
        if let Some(place) = self.place_of(&receiver).filter(|_| is_kotlin) {
            if self.is_null_at_times(&value, false) {
                self.null_elements.insert(place);
            }
        }
    }

    /// Whether Kotlin takes a value for one that can be null.
    pub fn can_be_null(&self, expr: &ast::Expr) -> bool {
        self.is_null_at_times(expr, true)
    }

    /// `for_kotlin`: a field that can change is never sure there, even right after a check.
    fn is_null_at_times(&self, expr: &ast::Expr, for_kotlin: bool) -> bool {
        let expr = &bare(expr);
        match expr {
            ast::Expr::Literal(it) => it.kind() == Some(SyntaxKind::NULL_KW),
            ast::Expr::CastExpr(it) => {
                !matches!(it.ty(), Some(ast::Type::PrimitiveType(_)))
                    && it
                        .expr()
                        .is_some_and(|it| self.is_null_at_times(&it, for_kotlin))
            }
            ast::Expr::ConditionalExpr(it) => [it.then_expr(), it.else_expr()]
                .into_iter()
                .flatten()
                .any(|it| self.is_null_at_times(&it, for_kotlin)),
            ast::Expr::AssignExpr(it) => {
                it.op_token().is_some_and(|op| op.kind() == SyntaxKind::EQ)
                    && it
                        .rhs()
                        .is_some_and(|it| self.is_null_at_times(&it, for_kotlin))
            }
            ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_) => {
                let Some(place) = self.place_of(expr) else {
                    let name = match expr {
                        ast::Expr::NameExpr(it) => it.name_ref(),
                        ast::Expr::FieldAccess(it) => it.name_ref(),
                        _ => None,
                    };
                    let Some(Definition::Field(field)) = name.and_then(|it| self.meaning(&it))
                    else {
                        return false;
                    };
                    let flags = hir::field_flags(self.db, *field);
                    return flags
                        .is_some_and(|it| it.null_annotation() == NullAnnotation::Nullable);
                };
                self.nullable.contains(&place)
                    && (for_kotlin && !self.keeps_its_value(expr, place)
                        || !self.is_known(expr.syntax(), place, for_kotlin))
            }
            ast::Expr::ArrayAccess(it) => it
                .array()
                .and_then(|it| self.place_of(&it))
                .is_some_and(|it| self.null_elements.contains(&it)),
            ast::Expr::MethodCall(it) => {
                let Some(name) = it.name_ref() else {
                    return false;
                };
                // `Collection<*>` has elements of the type `Any?`.
                if let Ty::Wildcard(Wildcard::Capture { lower: None, upper }) = self.type_of(expr) {
                    let is_any = |it: &Ty| {
                        it.as_class()
                            .is_some_and(|it| it.binary_name(self.db) == "java/lang/Object")
                    };
                    if for_kotlin && is_any(&upper) {
                        return true;
                    }
                }
                if let Some(place) = self.place(&name) {
                    return self.nullable.contains(&place);
                }
                let Some(Definition::Method(method)) = self.meaning(&name) else {
                    return false;
                };
                if for_kotlin && self.gives_argument_back(*method, it) {
                    return true;
                }
                let of_nulls = it
                    .receiver()
                    .and_then(|it| self.place_of(&it))
                    .is_some_and(|it| self.null_elements.contains(&it));
                if of_nulls
                    && matches!(
                        name.text().as_str(),
                        "get" | "getFirst" | "getLast" | "remove" | "removeFirst" | "removeLast"
                    )
                {
                    return !matches!(self.type_of(expr), Ty::Primitive(_));
                }
                self.library_gives_null(*method)
            }
            ast::Expr::SwitchExpr(it) => {
                let cases = it.block().into_iter().flat_map(|it| it.cases());
                cases.flat_map(|it| it.statements()).any(|it| match it {
                    ast::Stmt::ExprStmt(it) => it
                        .expr()
                        .is_some_and(|it| self.is_null_at_times(&it, for_kotlin)),
                    ast::Stmt::YieldStmt(it) => it
                        .expr()
                        .is_some_and(|it| self.is_null_at_times(&it, for_kotlin)),
                    _ => false,
                })
            }
            _ => false,
        }
    }

    /// Whether what a check says of a name still holds for Kotlin afterwards.
    fn keeps_its_value(&self, expr: &ast::Expr, place: Place) -> bool {
        let field = self
            .declaration(place)
            .and_then(|it| it.parent())
            .filter(|it| it.kind() == SyntaxKind::FIELD_DECL);
        let Some(field) = field else { return true };
        let of_this = match bare(expr) {
            ast::Expr::NameExpr(_) => true,
            ast::Expr::FieldAccess(it) => matches!(it.receiver(), Some(ast::Expr::ThisExpr(_))),
            _ => false,
        };
        let modifiers = field.children().find_map(ast::ModifierList::cast);
        let has = |kind| modifiers.as_ref().is_some_and(|it| it.has(kind));
        let is_value =
            has(SyntaxKind::FINAL_KW) || has(SyntaxKind::PRIVATE_KW) && !self.is_written(place);
        of_this && is_value
    }

    /// `<T> T checked(T it)` with a value that can be null: Kotlin takes `It?` for `T`.
    fn gives_argument_back(&self, method: MethodId, call: &ast::MethodCall) -> bool {
        let sig = hir::method_sig(self.db, method);
        let is_own =
            matches!(&sig.ret, Ty::TypeParam(it) if it.owner == GenericOwner::Method(method));
        let args = call.arg_list().into_iter().flat_map(|it| it.args());
        is_own
            && args
                .zip(&sig.params)
                .any(|(arg, param)| *param == sig.ret && self.can_be_null(&arg))
    }

    /// Whether a check in front of a name tells Kotlin that it isn't null.
    pub fn is_known_not_null(&self, expr: &ast::Expr) -> bool {
        self.place_of(expr).is_some_and(|it| {
            self.keeps_its_value(expr, it) && self.is_known(expr.syntax(), it, true)
        })
    }

    /// Whether `(It) value` has to be `value as It?`.
    pub fn is_cast_to_nullable(&self, cast: &ast::CastExpr) -> bool {
        let (Some(value), Some(ty)) = (cast.expr(), cast.ty()) else {
            return false;
        };
        if self.can_be_null(&value) {
            return true;
        }
        let to = self.sema.resolve_type(self.file, &ty);
        let is_checked = self
            .place_of(&value)
            .is_some_and(|it| self.is_known(value.syntax(), it, true));
        self.is_unbounded(&self.type_of(&value))
            && !matches!(to, Ty::TypeParam(_) | Ty::Primitive(_))
            && !is_checked
    }

    fn library_gives_null(&self, method: MethodId) -> bool {
        let Some(data) = hir::method_data(self.db, method) else {
            return false;
        };
        match data.flags.null_annotation() {
            NullAnnotation::Nullable => return true,
            NullAnnotation::NotNull => return false,
            NullAnnotation::Unknown => {}
        }
        let class = method.class.binary_name(self.db);
        let binary = hir::binary_null_annotations(self.db, method.class);
        let annotated = binary
            .as_ref()
            .and_then(|it| it.methods.get(method.idx as usize))
            .map(|it| NullAnnotation::of(it.annotations.iter().map(|it| it.name.as_str())));
        if annotated == Some(NullAnnotation::Nullable) {
            return true;
        }
        let owners = super::library::declaring_classes(self.db, method);
        owners
            .iter()
            .any(|owner| super::library::gives_null(owner, data.name.as_str(), data.params.len()))
            && !class.is_empty()
    }

    /// Whether Kotlin knows at `node` that a declaration isn't null: a check or an assignment
    /// comes first, and nothing changes the value in between.
    ///
    /// Kotlin forgets that the first value isn't null when the type says that it can be.
    fn is_known(&self, node: &SyntaxNode, place: Place, for_kotlin: bool) -> bool {
        let Some(declaration) = self.declaration(place) else {
            return false;
        };
        let is_field = declaration
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::FIELD_DECL);
        if is_field && self.is_written_outside_of_constructors(place) {
            return false;
        }
        let writes: &[SyntaxNode] = self.writes.get(&place).map_or(&[], Vec::as_slice);
        let mut child = node.clone();
        while let Some(parent) = child.parent() {
            if is_boundary(parent.kind()) {
                return false;
            }
            if parent.kind() == SyntaxKind::LAMBDA_EXPR && !writes.is_empty() {
                return false;
            }
            if self.parent_implies(&parent, &child, place, for_kotlin) {
                return true;
            }
            if matches!(parent.kind(), SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE) {
                if let Some(known) = self.earlier_statements_tell(&child, place, for_kotlin) {
                    return known;
                }
            }
            // The only write in it is the one that is checked at the end.
            let is_checked = ast::DoWhileStmt::cast(parent.clone())
                .and_then(|it| it.condition())
                .is_some_and(|it| {
                    let inside = |write: &&SyntaxNode| {
                        parent.text_range().contains_range(write.text_range())
                    };
                    let range = it.syntax().text_range();
                    self.implies(&it, place, true, for_kotlin)
                        && writes
                            .iter()
                            .filter(inside)
                            .all(|it| range.contains_range(it.text_range()))
                });
            if is_loop(parent.kind())
                && !is_checked
                && writes
                    .iter()
                    .any(|it| parent.text_range().contains_range(it.text_range()))
            {
                return false;
            }
            child = parent;
        }
        false
    }

    fn is_written_outside_of_constructors(&self, field: Place) -> bool {
        let Some(declaration) = self.declaration(field).and_then(|it| it.parent()) else {
            return true;
        };
        let modifiers = declaration.children().find_map(ast::ModifierList::cast);
        !modifiers.is_some_and(|it| it.has(SyntaxKind::FINAL_KW)) && self.is_written_later(field)
    }

    /// Whether anything but a constructor or an initializer writes a field.
    pub fn is_written_later(&self, field: Place) -> bool {
        let own_class = self.declaration(field).and_then(|it| {
            it.ancestors()
                .find(|it| it.kind() == SyntaxKind::CLASS_BODY)
        });
        self.writes.get(&field).is_some_and(|writes| {
            writes.iter().any(|write| {
                let place = write
                    .ancestors()
                    .find(|it| is_boundary(it.kind()) || it.kind() == SyntaxKind::LAMBDA_EXPR);
                place.is_none_or(|it| {
                    !matches!(
                        it.kind(),
                        SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::INITIALIZER_BLOCK
                    ) || it.parent() != own_class
                })
            })
        })
    }

    fn parent_implies(
        &self,
        parent: &SyntaxNode,
        child: &SyntaxNode,
        place: Place,
        for_kotlin: bool,
    ) -> bool {
        let is = |part: Option<&SyntaxNode>| part == Some(child);
        match parent.kind() {
            SyntaxKind::IF_STMT => {
                let Some(it) = ast::IfStmt::cast(parent.clone()) else {
                    return false;
                };
                let Some(condition) = it.condition() else {
                    return false;
                };
                is(it.then_branch().as_ref().map(|it| it.syntax()))
                    && self.implies(&condition, place, true, for_kotlin)
                    || is(it.else_branch().as_ref().map(|it| it.syntax()))
                        && self.implies(&condition, place, false, for_kotlin)
            }
            SyntaxKind::CONDITIONAL_EXPR => {
                let Some(it) = ast::ConditionalExpr::cast(parent.clone()) else {
                    return false;
                };
                let Some(condition) = it.condition() else {
                    return false;
                };
                is(it.then_expr().as_ref().map(|it| it.syntax()))
                    && self.implies(&condition, place, true, for_kotlin)
                    || is(it.else_expr().as_ref().map(|it| it.syntax()))
                        && self.implies(&condition, place, false, for_kotlin)
            }
            SyntaxKind::BINARY_EXPR => {
                let Some(it) = ast::BinaryExpr::cast(parent.clone()) else {
                    return false;
                };
                let Some(first) = it.lhs().filter(|it| it.syntax() != child) else {
                    return false;
                };
                match it.op_kind() {
                    Some(SyntaxKind::AMP_AMP) => self.implies(&first, place, true, for_kotlin),
                    Some(SyntaxKind::PIPE_PIPE) => self.implies(&first, place, false, for_kotlin),
                    _ => false,
                }
            }
            SyntaxKind::WHILE_STMT => {
                let Some(it) = ast::WhileStmt::cast(parent.clone()) else {
                    return false;
                };
                is(it.body().as_ref().map(|it| it.syntax()))
                    && it
                        .condition()
                        .is_some_and(|it| self.implies(&it, place, true, for_kotlin))
            }
            SyntaxKind::FOR_STMT => {
                let Some(it) = ast::ForStmt::cast(parent.clone()) else {
                    return false;
                };
                is(it.body().as_ref().map(|it| it.syntax()))
                    && it
                        .condition()
                        .is_some_and(|it| self.implies(&it, place, true, for_kotlin))
            }
            _ => false,
        }
    }

    /// Whether a condition that is `truth` says that a declaration isn't null.
    fn implies(&self, condition: &ast::Expr, place: Place, truth: bool, for_kotlin: bool) -> bool {
        match bare(condition) {
            ast::Expr::UnaryExpr(it)
                if it
                    .op_token()
                    .is_some_and(|it| it.kind() == SyntaxKind::BANG) =>
            {
                it.operand()
                    .is_some_and(|it| self.implies(&it, place, !truth, for_kotlin))
            }
            ast::Expr::BinaryExpr(it) => {
                let (Some(lhs), Some(rhs)) = (it.lhs(), it.rhs()) else {
                    return false;
                };
                match it.op_kind() {
                    Some(SyntaxKind::AMP_AMP) if truth => {
                        self.implies(&lhs, place, true, for_kotlin)
                            || self.implies(&rhs, place, true, for_kotlin)
                    }
                    Some(SyntaxKind::PIPE_PIPE) if !truth => {
                        self.implies(&lhs, place, false, for_kotlin)
                            || self.implies(&rhs, place, false, for_kotlin)
                    }
                    Some(SyntaxKind::AMP_AMP) => {
                        self.implies(&lhs, place, false, for_kotlin)
                            && self.implies(&rhs, place, false, for_kotlin)
                    }
                    Some(SyntaxKind::PIPE_PIPE) => {
                        self.implies(&lhs, place, true, for_kotlin)
                            && self.implies(&rhs, place, true, for_kotlin)
                    }
                    Some(op @ (SyntaxKind::EQ_EQ | SyntaxKind::NEQ)) => {
                        let other = match (is_null(&lhs), is_null(&rhs)) {
                            (true, _) => rhs,
                            (_, true) => lhs,
                            _ => return false,
                        };
                        // `(it = next()) != null` tells Kotlin nothing.
                        let other = match bare(&other) {
                            ast::Expr::AssignExpr(it) if !for_kotlin => it.lhs(),
                            _ => Some(other),
                        };
                        (op == SyntaxKind::NEQ) == truth
                            && other.and_then(|it| self.place_of(&it)) == Some(place)
                    }
                    _ => false,
                }
            }
            ast::Expr::InstanceofExpr(it) => {
                truth && it.expr().and_then(|it| self.place_of(&it)) == Some(place)
            }
            _ => false,
        }
    }

    /// What the statements before `child` tell: known, unknown, or nothing.
    fn earlier_statements_tell(
        &self,
        child: &SyntaxNode,
        place: Place,
        for_kotlin: bool,
    ) -> Option<bool> {
        let writes: &[SyntaxNode] = self.writes.get(&place).map_or(&[], Vec::as_slice);
        let mut earlier = child.prev_sibling();
        while let Some(stmt) = earlier {
            earlier = stmt.prev_sibling();
            let Some(statement) = ast::Stmt::cast(stmt.clone()) else {
                continue;
            };
            if let ast::Stmt::ExprStmt(it) = &statement {
                if let Some(ast::Expr::AssignExpr(it)) = it.expr() {
                    let to = it.lhs().and_then(|it| self.place_of(&it));
                    if to == Some(place) {
                        return Some(it.rhs().is_some_and(|it| !self.can_be_null(&it)));
                    }
                }
            }
            if let ast::Stmt::LocalVarDecl(it) = &statement {
                let own = it.declarators().find(|it| {
                    it.name()
                        .is_some_and(|it| it.syntax().text_range() == place)
                });
                if let Some(own) = own {
                    let known = own.initializer().is_some_and(|it| !self.can_be_null(&it));
                    return Some(known && !for_kotlin);
                }
            }
            if let ast::Stmt::IfStmt(it) = &statement {
                if self.fills(it, place, for_kotlin) {
                    return Some(true);
                }
            }
            if writes
                .iter()
                .any(|it| stmt.text_range().contains_range(it.text_range()))
            {
                return Some(false);
            }
            if let ast::Stmt::IfStmt(it) = &statement {
                let leaves = it.then_branch().is_some_and(|it| !can_complete(&it));
                if leaves
                    && it.else_branch().is_none()
                    && it
                        .condition()
                        .is_some_and(|it| self.implies(&it, place, false, for_kotlin))
                {
                    return Some(true);
                }
            }
            if self.surely_uses_a_member(&statement, place) {
                return Some(true);
            }
        }
        None
    }

    /// `if (it == null) it = new It();`
    fn fills(&self, stmt: &ast::IfStmt, place: Place, for_kotlin: bool) -> bool {
        let condition = stmt.condition();
        if stmt.else_branch().is_some()
            || !condition.is_some_and(|it| self.implies(&it, place, false, for_kotlin))
        {
            return false;
        }
        let statements: Vec<ast::Stmt> = match stmt.then_branch() {
            Some(ast::Stmt::Block(it)) => it.statements().collect(),
            Some(it) => vec![it],
            None => return false,
        };
        let mut is_filled = false;
        for it in statements {
            let assigned = match &it {
                ast::Stmt::ExprStmt(it) => match it.expr() {
                    Some(ast::Expr::AssignExpr(it))
                        if it.lhs().and_then(|it| self.place_of(&it)) == Some(place) =>
                    {
                        it.rhs()
                    }
                    _ => None,
                },
                _ => None,
            };
            match assigned {
                Some(value) => is_filled = !self.can_be_null(&value),
                None => {
                    let writes = self.writes.get(&place).map_or(&[][..], Vec::as_slice);
                    let range = it.syntax().text_range();
                    if writes
                        .iter()
                        .any(|it| range.contains_range(it.text_range()))
                    {
                        return false;
                    }
                }
            }
        }
        is_filled
    }

    /// `name.length();`: the statement has thrown if the name is null.
    fn surely_uses_a_member(&self, statement: &ast::Stmt, place: Place) -> bool {
        let start = match statement {
            ast::Stmt::ExprStmt(it) => it.syntax(),
            ast::Stmt::LocalVarDecl(it) => it.syntax(),
            _ => return false,
        };
        let mut open = vec![start.clone()];
        while let Some(node) = open.pop() {
            if matches!(
                node.kind(),
                SyntaxKind::LAMBDA_EXPR
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::CONDITIONAL_EXPR
                    | SyntaxKind::SWITCH_EXPR
                    | SyntaxKind::METHOD_REF
            ) {
                continue;
            }
            if let Some(it) = ast::BinaryExpr::cast(node.clone()) {
                if matches!(
                    it.op_kind(),
                    Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
                ) {
                    open.extend(it.lhs().map(|it| it.syntax().clone()));
                    continue;
                }
            }
            let receiver = match node.kind() {
                SyntaxKind::METHOD_CALL => {
                    ast::MethodCall::cast(node.clone()).and_then(|it| it.receiver())
                }
                SyntaxKind::FIELD_ACCESS => {
                    ast::FieldAccess::cast(node.clone()).and_then(|it| it.receiver())
                }
                _ => None,
            };
            if receiver.and_then(|it| self.place_of(&it)) == Some(place) {
                return true;
            }
            open.extend(node.children());
        }
        false
    }

    /// Whether a method of this file is overridden somewhere in the project.
    pub fn is_overridden(&self, method: MethodId) -> bool {
        let Some(data) = hir::method_data(self.db, method) else {
            return false;
        };
        if data.flags.contains(Modifiers::STATIC) || data.flags.contains(Modifiers::PRIVATE) {
            return false;
        }
        let name = data.name.clone();
        let below = hir::source_subclasses(self.db, method.class);
        below.into_iter().any(|class| {
            hir::methods_named(self.db, class, name.as_str())
                .into_iter()
                .any(|idx| {
                    let own = MethodId { class, idx };
                    let found = overridden_methods(self.db, own);
                    found.methods.iter().any(|it| it.method == method)
                })
        })
    }
}
