//! semadex: changes the type of a declaration and follows it through the code. The change is
//! made in a copy of the project; what no longer fits there tells which declaration has to change
//! next, until everything fits or something can't.

use base_db::{Db, SourceFile};
use hir::{Definition, Semantics, Ty};
use ide_db::{search::find_references, TextEdit};
use ide_diagnostics::{Diagnostic, DiagnosticCode};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    rename,
    rename::SourceChange,
    trial::{described, Draft},
    FileId, FilePosition,
};

/// How many rounds of changes are tried: a project where each one leads to more is too big for it.
const MOST_ROUNDS: usize = 60;

/// The type that a declaration is written with.
pub(crate) fn written_type(name: &ast::Name) -> Option<ast::Type> {
    let declaration = name.syntax().parent()?;
    match declaration.kind() {
        SyntaxKind::METHOD_DECL => ast::MethodDecl::cast(declaration)?.return_type(),
        SyntaxKind::PARAM => ast::Param::cast(declaration)?.ty(),
        SyntaxKind::VARIABLE_DECLARATOR => {
            declaration.parent()?.children().find_map(ast::Type::cast)
        }
        _ => None,
    }
}

/// `int sizes[]` has a part of its type behind the name.
fn has_dimensions_behind(name: &ast::Name) -> bool {
    let after = name.syntax().siblings_with_tokens(syntax::Direction::Next);
    let mut after = after.skip(1).filter(|it| !it.kind().is_trivia());
    let Some(mut next) = after.next() else {
        return false;
    };
    if next.kind() == SyntaxKind::PARAM_LIST {
        match after.next() {
            Some(it) => next = it,
            None => return false,
        }
    }
    next.kind() == SyntaxKind::L_BRACK
}

/// A declaration, by the place of its name in the project as it is.
type Place = (FileId, TextSize);

struct Migration<'a> {
    db: &'a dyn Db,
    draft: Draft<'a>,
    changed: FxHashSet<Place>,
}

/// What `name` becomes, with everything that has to change with it.
pub(crate) fn change(
    db: &dyn Db,
    position: FilePosition,
    new_type: &str,
) -> Result<SourceChange, String> {
    let file = base_db::source_file(db, position.file_id).ok_or("there is no such file")?;
    let root = base_db::parse(db, file).syntax_node();
    let name = syntax::algo::pick_ident_token(&root, position.offset)
        .and_then(|token| token.parent())
        .and_then(ast::Name::cast)
        .ok_or("it is no declaration with a type")?;
    let old = written_type(&name).ok_or("it is written without a type")?;
    let (short, imports) = shortened(new_type)?;
    if old.syntax().text() == short.as_str() {
        return Err(format!("it is a `{short}` already"));
    }
    let mut migration = Migration {
        db,
        draft: Draft::new(db, imports),
        changed: FxHashSet::default(),
    };
    let start = name.syntax().text_range().start();
    migration.migrate((position.file_id, start), &short)?;
    migration.follow()?;
    Ok(migration.draft.into_change())
}

/// `java.util.List<java.lang.String>` as `List<String>`, with the full names.
pub(crate) fn shortened(ty: &str) -> Result<(String, FxHashMap<String, String>), String> {
    let parsed = ast::CompilationUnit::parse(&format!("class A {{ {ty} a; }}"));
    let root = parsed.syntax_node();
    let node = root
        .descendants()
        .find_map(ast::FieldDecl::cast)
        .and_then(|field| field.ty())
        .filter(|_| parsed.errors().is_empty())
        .ok_or_else(|| format!("`{ty}` is no type"))?;
    if node.syntax().text() != ty {
        return Err(format!("`{ty}` is no type"));
    }
    let base = node.syntax().text_range().start();
    let mut imports = FxHashMap::default();
    let mut cuts = Vec::new();
    let types = node.syntax().descendants().filter_map(ast::ClassType::cast);
    for class in types {
        let segments = class.segments();
        let is_package = |it: &smol_str::SmolStr| it.starts_with(|c: char| c.is_lowercase());
        let packages = segments.iter().take_while(|it| is_package(it)).count();
        let (Some(first), true) = (segments.get(packages), packages > 0) else {
            continue;
        };
        let full = segments[..=packages].join(".");
        let text = class.syntax().text().to_string();
        let prefix = full.len() - first.len();
        let already = cuts.iter().any(|(cut, _): &(TextRange, String)| {
            cut.start() == class.syntax().text_range().start() - base
        });
        if already || !text.starts_with(&full) {
            continue;
        }
        let start = class.syntax().text_range().start() - base;
        let end = start + TextSize::from(prefix as u32);
        cuts.push((TextRange::new(start, end), String::new()));
        imports.insert(first.to_string(), full);
    }
    let mut short = ty.to_owned();
    cuts.sort_by_key(|(range, _)| range.start());
    for (range, _) in cuts.iter().rev() {
        short.replace_range(usize::from(range.start())..usize::from(range.end()), "");
    }
    Ok((short, imports))
}

impl Migration<'_> {
    /// Changes the type of a declaration and of those that must have the same one.
    fn migrate(&mut self, place: Place, new_type: &str) -> Result<(), String> {
        let db = self.db;
        let mut related = vec![place];
        while let Some((file_id, offset)) = related.pop() {
            if !self.changed.insert((file_id, offset)) {
                continue;
            }
            let file = base_db::source_file(db, file_id).ok_or("it is declared in a library")?;
            if ide_db::search::is_library_file(db, file) {
                return Err("it is declared in a library".to_owned());
            }
            let root = base_db::parse(db, file).syntax_node();
            let name = root
                .token_at_offset(offset)
                .right_biased()
                .and_then(|token| token.parent())
                .and_then(ast::Name::cast)
                .ok_or("a declaration isn't found again")?;
            let told = format!("`{}`", name.text());
            let ty = written_type(&name).ok_or(format!("{told} is written without a type"))?;
            if has_dimensions_behind(&name) {
                return Err(format!("{told} has `[]` behind its name"));
            }
            let range = ty.syntax().text_range();
            self.draft
                .edit(file_id, TextEdit::replace(range, new_type))?;
            self.draft.watch(file_id);
            // `int a, b;` have one type.
            let declaration = name.syntax().parent().ok_or("it has no declaration")?;
            if declaration.kind() == SyntaxKind::VARIABLE_DECLARATOR {
                let all = declaration
                    .parent()
                    .into_iter()
                    .flat_map(|it| it.children());
                let names = all.filter_map(ast::VariableDeclarator::cast);
                let names = names.filter_map(|it| it.name());
                self.changed
                    .extend(names.map(|it| (file_id, it.syntax().text_range().start())));
            }
            let sema = Semantics::new(db);
            for method in overriding(db, &sema, file, &declaration)? {
                related.push(match declaration.kind() {
                    SyntaxKind::PARAM => parameter(db, method, index(&declaration))
                        .ok_or(format!("the parameter {told} is in a library too"))?,
                    _ => {
                        let named = Definition::Method(method).source(db);
                        let named =
                            named.ok_or(format!("{told} overrides a method of a library"))?;
                        (named.file.file_id(db), named.focus_range.start())
                    }
                });
            }
            if let Some(definition) = sema.classify_name(file, &name) {
                self.watch_uses(&definition);
            }
            if declaration.kind() == SyntaxKind::PARAM {
                let owner = declaration.ancestors().skip(1);
                let owner = owner
                    .filter(|it| {
                        matches!(
                            it.kind(),
                            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL
                        )
                    })
                    .find_map(|it| sema.method_of_decl(file, &it));
                if let Some(owner) = owner {
                    self.watch_uses(&Definition::Method(owner));
                }
            }
        }
        Ok(())
    }

    fn watch_uses(&mut self, definition: &Definition) {
        if matches!(definition, Definition::Local(_)) {
            return;
        }
        let mut uses = find_references(self.db, definition);
        if let Definition::Field(field) = definition {
            for (method, _) in rename::field_accessors(self.db, *field) {
                uses.extend(find_references(self.db, &Definition::Method(method)));
            }
        }
        let mut files: Vec<FileId> = uses.iter().map(|it| it.file_id).collect();
        // The constructor of a record has its components.
        if let Some(class) = definition.container_class() {
            let is_record = hir::class_data(self.db, class)
                .is_some_and(|data| data.kind == hir::ClassKind::Record);
            if is_record {
                let uses = find_references(self.db, &Definition::Class(class));
                files.extend(uses.iter().map(|it| it.file_id));
            }
        }
        files.sort();
        files.dedup();
        for file_id in files {
            self.draft.watch(file_id);
        }
    }

    fn follow(&mut self) -> Result<(), String> {
        for _ in 0..MOST_ROUNDS {
            let new = self.draft.new_problems();
            if new.is_empty() {
                return Ok(());
            }
            let mut stuck = Vec::new();
            let mut solved = false;
            for (file_id, problem) in &new {
                match self.solve(*file_id, problem)? {
                    // The places of the others are no longer right.
                    true => {
                        solved = true;
                        break;
                    }
                    false => stuck.push(described(self.draft.trial.db(), *file_id, problem)),
                }
            }
            if !solved {
                let more = stuck.len().saturating_sub(3);
                stuck.truncate(3);
                let mut reason = format!("it doesn't fit everywhere: {}", stuck.join("; "));
                if more > 0 {
                    reason.push_str(&format!("; and {more} more"));
                }
                return Err(reason);
            }
        }
        Err("too much has to change with it".to_owned())
    }

    /// Changes what makes a problem go away, if that is known.
    fn solve(&mut self, file_id: FileId, problem: &Diagnostic) -> Result<bool, String> {
        if problem.code == DiagnosticCode::UnresolvedType {
            return self.draft.import(file_id, problem.range);
        }
        let place = {
            let db = self.draft.trial.db();
            let Some(file) = base_db::source_file(db, file_id) else {
                return Ok(false);
            };
            let root = base_db::parse(db, file).syntax_node();
            let around = match root.covering_element(problem.range) {
                syntax::SyntaxElement::Node(node) => Some(node),
                syntax::SyntaxElement::Token(token) => token.parent(),
            };
            let Some(around) = around else {
                return Ok(false);
            };
            self.next_change(db, file, &around)
        };
        match place {
            Some(Next::Declaration(place, ty)) if !self.changed.contains(&place) => {
                self.migrate(place, &ty)?;
                Ok(true)
            }
            Some(Next::Literal(range, text)) => {
                let start = self.draft.original(file_id, range.start());
                let end = self.draft.original(file_id, range.end());
                let (Some(start), Some(end)) = (start, end) else {
                    return Ok(false);
                };
                let edit = TextEdit::replace(TextRange::new(start, end), text);
                self.draft.edit(file_id, edit)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn next_change(&self, db: &dyn Db, file: SourceFile, around: &SyntaxNode) -> Option<Next> {
        let sema = Semantics::new(db);
        let is_expression = |node: &SyntaxNode| ast::Expr::can_cast(node.kind());
        let mut values: Vec<SyntaxNode> = Vec::new();
        let whole = around.ancestors().find(is_expression);
        // A call with an argument that doesn't fit is told at its name or its arguments.
        let call = around.ancestors().find_map(|node| match node.kind() {
            SyntaxKind::ARG_LIST => node.parent(),
            SyntaxKind::METHOD_CALL
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL => Some(node),
            _ => None,
        });
        let arguments = call.into_iter().flat_map(|call| call.children());
        let arguments = arguments.filter_map(ast::ArgList::cast);
        let arguments = arguments.flat_map(|list| list.args().collect::<Vec<_>>());
        values.extend(whole);
        values.extend(arguments.map(|it| it.syntax().clone()));
        // `var total = …` and `for (int id : ids)` are told at the declaration.
        for node in around.ancestors().take(3) {
            let value = match node.kind() {
                SyntaxKind::VARIABLE_DECLARATOR => ast::VariableDeclarator::cast(node)
                    .and_then(|it| it.initializer())
                    .map(|it| it.syntax().clone()),
                SyntaxKind::FOREACH_STMT => ast::ForeachStmt::cast(node)
                    .and_then(|it| it.iterable())
                    .map(|it| it.syntax().clone()),
                SyntaxKind::RETURN_STMT => ast::ReturnStmt::cast(node)
                    .and_then(|it| it.expr())
                    .map(|it| it.syntax().clone()),
                _ => None,
            };
            values.extend(value);
        }
        values
            .iter()
            .find_map(|value| self.fitting(db, &sema, file, value))
    }

    /// What has to change so that a value fits to where it goes: the declaration that it goes to,
    /// or the one that it comes from if the other has just been changed.
    fn fitting(
        &self,
        db: &dyn Db,
        sema: &Semantics<'_>,
        file: SourceFile,
        value: &SyntaxNode,
    ) -> Option<Next> {
        let platform = hir::Platform::of_file(db, file);
        let own = ast::Expr::cast(value.clone())?;
        let is_iterated = value
            .parent()
            .and_then(ast::ForeachStmt::cast)
            .is_some_and(|it| it.iterable().is_some_and(|it| it.syntax() == value));
        let mut given = sema.type_of_expr(file, &own)?;
        if is_iterated {
            given = element(db, platform, &given)?;
        }
        if let Some(next) = self.through_receiver(db, sema, file, value, &given) {
            return Some(next);
        }
        let into = destination(db, sema, file, value)?;
        let wanted = sema.resolve_type(file_of(db, &into)?, &written_type(&into.1)?);
        if given.contains_unknown()
            || wanted.is_unknown()
            || hir::is_assignable(db, platform, &given, &wanted)
        {
            return None;
        }
        let place = |file_id: FileId, name: &ast::Name| {
            let start = name.syntax().text_range().start();
            Some((file_id, self.draft.original(file_id, start)?))
        };
        let goes_to = place(into.0, &into.1)?;
        if !self.changed.contains(&goes_to) {
            return Some(Next::Declaration(goes_to, given.display(db)));
        }
        if let Some(text) = literal(&own, &wanted, db) {
            return Some(Next::Literal(value.text_range(), text));
        }
        if !is_iterated {
            if let Some(next) = self.from_receiver(db, sema, file, &own, &given, &wanted) {
                return Some(next);
            }
            if let Some(next) = created(db, &own, &wanted) {
                return Some(next);
            }
        }
        sources(db, sema, file, &own).into_iter().find_map(|from| {
            let ty = sema.resolve_type(file_of(db, &from)?, &written_type(&from.1)?);
            if hir::is_assignable(db, platform, &ty, &wanted) {
                return None;
            }
            let ty = match is_iterated {
                true => return None,
                false => written_type(&into.1)?.syntax().text().to_string(),
            };
            let from = place(from.0, &from.1)?;
            (!self.changed.contains(&from)).then_some(Next::Declaration(from, ty))
        })
    }
}

impl Migration<'_> {
    /// `names.add(1)` for a `List<String> names`.
    fn through_receiver(
        &self,
        db: &dyn Db,
        sema: &Semantics<'_>,
        file: SourceFile,
        value: &SyntaxNode,
        given: &Ty,
    ) -> Option<Next> {
        let value = outermost(value);
        let list = value.parent().and_then(ast::ArgList::cast)?;
        let index = list.args().position(|it| *it.syntax() == value)?;
        let call = list.syntax().parent().and_then(ast::MethodCall::cast)?;
        let method = called(sema, file, &list)?;
        let parameter = hir::method_sig(db, method).params.get(index)?.clone();
        let (place, ty) = self.receiver(db, sema, file, &call, method, &parameter, given)?;
        if self.changed.contains(&place) {
            // Its new argument is what the value has to be.
            let platform = hir::Platform::of_file(db, file);
            let receiver = sema.type_of_expr(file, &call.receiver()?)?;
            let subst = hir::Subst::for_receiver(db, platform, &receiver);
            let wanted = parameter.subst(&subst);
            let own = ast::Expr::cast(value.clone())?;
            if let Some(text) = literal(&own, &wanted, db) {
                return Some(Next::Literal(value.text_range(), text));
            }
            return self.source_to(db, sema, file, &own, &wanted);
        }
        Some(Next::Declaration(place, ty))
    }

    /// `String name = names.get(0)` for a `List<Integer> names`.
    fn from_receiver(
        &self,
        db: &dyn Db,
        sema: &Semantics<'_>,
        file: SourceFile,
        value: &ast::Expr,
        given: &Ty,
        wanted: &Ty,
    ) -> Option<Next> {
        let ast::Expr::MethodCall(call) = value else {
            return None;
        };
        if given.is_primitive() || wanted.is_primitive() {
            return None;
        }
        let method = called(sema, file, &call.arg_list()?)?;
        let result = hir::method_sig(db, method).ret.clone();
        let (place, ty) = self.receiver(db, sema, file, call, method, &result, wanted)?;
        (!self.changed.contains(&place)).then_some(Next::Declaration(place, ty))
    }

    /// The first declaration that `value` comes from and that isn't changed yet.
    fn source_to(
        &self,
        db: &dyn Db,
        sema: &Semantics<'_>,
        file: SourceFile,
        value: &ast::Expr,
        wanted: &Ty,
    ) -> Option<Next> {
        let all = sources(db, sema, file, value).into_iter();
        let mut places = all.filter_map(|(file_id, name)| {
            let start = name.syntax().text_range().start();
            Some((file_id, self.draft.original(file_id, start)?))
        });
        let place = places.find(|it| !self.changed.contains(it))?;
        Some(Next::Declaration(place, wanted.display(db)))
    }

    /// The declaration of what a method is called on, with the type argument that makes `member`,
    /// a type in its signature, the one that is `wanted`.
    #[allow(clippy::too_many_arguments)]
    fn receiver(
        &self,
        db: &dyn Db,
        sema: &Semantics<'_>,
        file: SourceFile,
        call: &ast::MethodCall,
        method: hir::MethodId,
        member: &Ty,
        wanted: &Ty,
    ) -> Option<(Place, String)> {
        let Ty::TypeParam(parameter) = member else {
            return None;
        };
        if parameter.owner != hir::GenericOwner::Class(method.class) {
            return None;
        }
        let platform = hir::Platform::of_file(db, file);
        let on = call.receiver()?;
        let (file_id, name) = declared(db, &named(sema, file, &on)?)?;
        let written = written_type(&name)?;
        let ty = sema.resolve_type(base_db::source_file(db, file_id)?, &written);
        let Ty::Class(class, arguments) = &ty else {
            return None;
        };
        let start = name.syntax().text_range().start();
        let place = (file_id, self.draft.original(file_id, start)?);
        let wanted = wanted.boxed(db, platform);
        let given = |ty: &Ty| {
            let above = hir::find_super(db, platform, ty, method.class)?;
            above.type_args().get(parameter.idx as usize).cloned()
        };
        if hir::is_assignable(db, platform, &wanted, &given(&ty)?) {
            return None;
        }
        (0..arguments.len()).find_map(|index| {
            let mut changed = arguments.to_vec();
            changed[index] = wanted.clone();
            let ty = Ty::class_with_args(*class, changed);
            (given(&ty)? == wanted).then(|| (place, ty.display(db)))
        })
    }
}

fn called(sema: &Semantics<'_>, file: SourceFile, list: &ast::ArgList) -> Option<hir::MethodId> {
    let body = sema.body_of(file, list.syntax())?;
    let inferred = sema.infer(body);
    let call = inferred.call_info(list.syntax().text_range())?;
    let fits = |it: &&hir::MethodCandidate| {
        let count = hir::method_sig(sema.db, it.id).params.len();
        count == list.args().count()
    };
    let mut fitting = call.candidates.iter().filter(fits);
    let only = fitting.next().filter(|_| fitting.next().is_none());
    call.chosen.or(only.map(|it| it.id))
}

/// `new ArrayList<Integer>()` where a `List<Long>` is wanted.
fn created(db: &dyn Db, value: &ast::Expr, wanted: &Ty) -> Option<Next> {
    let ast::Expr::NewExpr(new) = value else {
        return None;
    };
    let Some(ast::Type::ClassType(class)) = new.ty() else {
        return None;
    };
    let list = class.type_arg_list()?;
    let count = list.args().count();
    if count == 0 || count != wanted.type_args().len() {
        return None;
    }
    let arguments: Vec<String> = wanted.type_args().iter().map(|it| it.display(db)).collect();
    let text = format!("<{}>", arguments.join(", "));
    (list.syntax().text() != text.as_str()).then(|| Next::Literal(list.syntax().text_range(), text))
}

enum Next {
    Declaration(Place, String),
    Literal(TextRange, String),
}

fn file_of(db: &dyn Db, (file_id, _): &(FileId, ast::Name)) -> Option<SourceFile> {
    base_db::source_file(db, *file_id)
}

fn element(db: &dyn Db, platform: hir::Platform, ty: &Ty) -> Option<Ty> {
    if let Ty::Array(element) = ty {
        return Some((**element).clone());
    }
    let iterable = hir::lookup_class(db, platform, "java/lang/Iterable")?;
    let above = hir::find_super(db, platform, ty, iterable)?;
    let element = above.type_args().first()?.upper_bound(db, platform);
    Some(element)
}

/// `0` as a `Long` is `0L`.
fn literal(value: &ast::Expr, wanted: &Ty, db: &dyn Db) -> Option<String> {
    let text = value.syntax().text().to_string();
    let digits = text.strip_prefix('-').unwrap_or(&text);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    match wanted.display_qualified(db).as_str() {
        "java.lang.Long" => Some(format!("{text}L")),
        "java.lang.Double" => Some(format!("{text}.0")),
        "java.lang.Float" => Some(format!("{text}f")),
        _ => None,
    }
}

fn index(parameter: &SyntaxNode) -> usize {
    let before = parameter.siblings(syntax::Direction::Prev).skip(1);
    before.filter(|it| it.kind() == SyntaxKind::PARAM).count()
}

fn parameter_name(db: &dyn Db, method: hir::MethodId, index: usize) -> Option<(FileId, ast::Name)> {
    let source = Definition::Method(method).source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    let mut around = match root.covering_element(source.focus_range) {
        syntax::SyntaxElement::Node(node) => node,
        syntax::SyntaxElement::Token(token) => token.parent()?,
    };
    while !around
        .children()
        .any(|it| it.kind() == SyntaxKind::PARAM_LIST)
    {
        around = around.parent()?;
    }
    let list = around.children().find_map(ast::ParamList::cast)?;
    let all: Vec<ast::Param> = list.params().collect();
    let last = all.last().filter(|it| it.is_varargs());
    let param = all.get(index).or(last)?;
    Some((source.file.file_id(db), param.name()?))
}

fn parameter(db: &dyn Db, method: hir::MethodId, index: usize) -> Option<Place> {
    let (file_id, name) = parameter_name(db, method, index)?;
    Some((file_id, name.syntax().text_range().start()))
}

/// The methods that must have the same types as the one that `declaration` is or belongs to.
fn overriding(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    declaration: &SyntaxNode,
) -> Result<Vec<hir::MethodId>, String> {
    let mut around = declaration.ancestors();
    let method = match declaration.kind() {
        SyntaxKind::METHOD_DECL => declaration.clone(),
        SyntaxKind::PARAM => {
            let owner = around.nth(2);
            match owner.filter(|it| it.kind() == SyntaxKind::METHOD_DECL) {
                Some(owner) => owner,
                None => return Ok(Vec::new()),
            }
        }
        _ => return Ok(Vec::new()),
    };
    let own = sema.method_of_decl(file, &method);
    let own = own.ok_or("a method in a local class isn't followed")?;
    let mut family = rename::method_family(db, own);
    family.retain(|it| *it != own);
    let from_library = |it: &hir::MethodId| Definition::Method(*it).source(db).is_none();
    if family.iter().any(from_library) {
        return Err("it overrides a method of a library".to_owned());
    }
    Ok(family)
}

/// The value that `value` is a part of the result of: `(a ? b : c)`.
fn outermost(value: &SyntaxNode) -> SyntaxNode {
    let mut value = value.clone();
    while let Some(parent) = value.parent() {
        let goes_on = match parent.kind() {
            SyntaxKind::PAREN_EXPR => true,
            SyntaxKind::CONDITIONAL_EXPR => ast::ConditionalExpr::cast(parent.clone())
                .and_then(|it| it.condition())
                .is_some_and(|it| *it.syntax() != value),
            _ => false,
        };
        if !goes_on {
            break;
        }
        value = parent;
    }
    value
}

fn declared(db: &dyn Db, definition: &Definition) -> Option<(FileId, ast::Name)> {
    let source = definition.source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    let token = root.token_at_offset(source.focus_range.start());
    let name = token.right_biased()?.parent().and_then(ast::Name::cast)?;
    Some((source.file.file_id(db), name))
}

/// The declaration that a value is put into.
fn destination(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    value: &SyntaxNode,
) -> Option<(FileId, ast::Name)> {
    let value = outermost(value);
    let parent = value.parent()?;
    let file_id = file.file_id(db);
    match parent.kind() {
        SyntaxKind::VARIABLE_DECLARATOR => {
            Some((file_id, ast::VariableDeclarator::cast(parent)?.name()?))
        }
        SyntaxKind::FOREACH_STMT => {
            Some((file_id, ast::ForeachStmt::cast(parent)?.param()?.name()?))
        }
        SyntaxKind::ASSIGN_EXPR => {
            let assign = ast::AssignExpr::cast(parent)?;
            let into = assign.lhs()?;
            if *into.syntax() == value {
                return None;
            }
            declared(db, &named(sema, file, &into)?)
        }
        SyntaxKind::RETURN_STMT => {
            let owner = parent.ancestors().find(|it| {
                matches!(it.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL)
            })?;
            Some((file_id, ast::MethodDecl::cast(owner)?.name()?))
        }
        SyntaxKind::ARG_LIST => {
            let list = ast::ArgList::cast(parent.clone())?;
            let index = list.args().position(|it| *it.syntax() == value)?;
            parameter_name(db, called(sema, file, &list)?, index)
        }
        _ => None,
    }
}

fn named(sema: &Semantics<'_>, file: SourceFile, value: &ast::Expr) -> Option<Definition> {
    let name = match value {
        ast::Expr::NameExpr(it) => it.name_ref(),
        ast::Expr::FieldAccess(it) => it.name_ref(),
        ast::Expr::MethodCall(it) => it.name_ref(),
        ast::Expr::ParenExpr(it) => return named(sema, file, &it.expr()?),
        _ => None,
    };
    sema.classify_name_ref(file, &name?)
}

/// The declarations that a value comes from.
fn sources(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    value: &ast::Expr,
) -> Vec<(FileId, ast::Name)> {
    match value {
        ast::Expr::ConditionalExpr(it) => {
            let both = it.then_expr().into_iter().chain(it.else_expr());
            both.flat_map(|it| sources(db, sema, file, &it)).collect()
        }
        ast::Expr::ParenExpr(it) => {
            let inner = it.expr().into_iter();
            inner.flat_map(|it| sources(db, sema, file, &it)).collect()
        }
        _ => {
            let definition = named(sema, file, value);
            let declared = definition.and_then(|it| declared(db, &it));
            declared.into_iter().collect()
        }
    }
}
