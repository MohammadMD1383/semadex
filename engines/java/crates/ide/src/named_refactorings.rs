//! semadex: the refactorings that editors have dialogs for, as code actions. What a dialog would
//! ask for is written into one name, such as `b, a, int count = 1` for a signature.

use base_db::Db;
use hir::{class_data, ClassKind, Definition, Modifiers, Semantics};
use ide_db::{search::find_references, TextEdit};
use ide_diagnostics::DiagnosticCode;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    assists, change_signature, hierarchy_refactor, large_refactorings,
    move_refactoring::{self, MoveChoice, MoveInfo, MoveKind},
    navigation,
    rename::{self, SourceChange},
    trial, type_migration, FileId, FilePosition, HierarchyChoice, HierarchyWarning,
    IntroduceParameterObjectKind, IntroduceParameterObjectRequest, RefactorProblem,
};

/// A refactoring of the declaration at a place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRefactoring {
    pub id: &'static str,
    pub title: String,
    pub kind: &'static str,
    /// What it is told if nobody says otherwise, which also shows how it is written.
    pub name: Option<String>,
    /// Whether code that uses the declaration has to change with it.
    pub changes_uses: bool,
}

/// What a refactoring does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedChange {
    Edit(SourceChange),
    /// The file has nothing else in it.
    DeleteFile(FileId),
}

/// The declaration whose name is at a place.
struct Named {
    name: ast::Name,
    declaration: SyntaxNode,
}

fn named_at(db: &dyn Db, position: FilePosition) -> Option<Named> {
    let file = base_db::source_file(db, position.file_id)?;
    let root = base_db::parse(db, file).syntax_node();
    let token = syntax::algo::pick_ident_token(&root, position.offset)?;
    let name = token.parent().and_then(ast::Name::cast)?;
    let declaration = name.syntax().parent()?;
    Some(Named { name, declaration })
}

/// The refactorings for the declaration whose name is at `position`. Whether they can be done is
/// found out when one is chosen.
pub(crate) fn offered(db: &dyn Db, position: FilePosition) -> Vec<NamedRefactoring> {
    if let Some(name) = large_refactorings::anonymous_name(db, position) {
        return vec![NamedRefactoring {
            id: "name_anonymous",
            title: "Turn the anonymous class into one with a name".to_owned(),
            kind: "refactor.rewrite",
            name: Some(name),
            changes_uses: false,
        }];
    }
    let Some(Named { name, declaration }) = named_at(db, position) else {
        return Vec::new();
    };
    let mut offers = Vec::new();
    let mut offer = |id, title: String, kind, name: Option<String>, changes_uses| {
        offers.push(NamedRefactoring {
            id,
            title,
            kind,
            name,
            changes_uses,
        });
    };
    let kind = declaration.kind();
    let is_method = matches!(kind, SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL);
    let owner_kind = declaration
        .ancestors()
        .skip(1)
        .find_map(ast::TypeDecl::cast)
        .map(|t| t.syntax().kind());
    let in_annotation = owner_kind == Some(SyntaxKind::ANNOTATION_TYPE_DECL);
    if is_method && !in_annotation {
        if let Some(signature) = change_signature::signature(db, position) {
            let title = "Change the signature: all of it, or its parameters, as in \
                         `b, a, int count = 1` with what callers pass for a new one";
            offer(
                "signature",
                title.to_owned(),
                "refactor.rewrite",
                Some(signature),
                true,
            );
        }
        let several = change_signature::change_signature_info(db, position)
            .is_some_and(|info| info.parameters.len() > 1);
        let is_native = declaration
            .children()
            .find_map(ast::ModifierList::cast)
            .is_some_and(|list| list.has(SyntaxKind::NATIVE_KW));
        if several && !is_native {
            let class = match kind {
                SyntaxKind::METHOD_DECL => capitalized(&name.text()),
                _ => name.text().to_string(),
            };
            offer(
                "parameter_object",
                "Put the parameters into a class, some of them as in `Range(from, to)`".to_owned(),
                "refactor.extract",
                Some(format!("{class}Parameters")),
                true,
            );
        }
    }
    if let Some((definition, _)) = assists::boolean_at(db, position) {
        let old = definition
            .name(db)
            .map(|n| n.to_string())
            .unwrap_or_default();
        offer(
            "invert_boolean",
            format!("Turn `{old}` around, to mean the opposite"),
            "refactor.rewrite",
            Some(assists::inverted_name(&old)),
            true,
        );
    }
    if let Some(ty) = type_migration::written_type(&name) {
        offer(
            "change_type",
            "Change the type, and that of all that it is given to or comes from".to_owned(),
            "refactor.rewrite",
            Some(ty.syntax().text().to_string()),
            true,
        );
    }
    if let Some(ty) = large_refactorings::full_type(db, position) {
        offer(
            "type_arguments",
            "Give the raw type its type arguments".to_owned(),
            "refactor.rewrite",
            Some(ty),
            true,
        );
    }
    if let Some(class) = large_refactorings::result_class(db, position).filter(|_| !in_annotation) {
        offer(
            "wrap_result",
            "Put the result into an object of a new class, as in `Total(amount)`".to_owned(),
            "refactor.rewrite",
            Some(class),
            true,
        );
    }
    if large_refactorings::has_factory(db, position) {
        offer(
            "factory_method",
            "Replace the constructor with a static method".to_owned(),
            "refactor.rewrite",
            Some("create".to_owned()),
            true,
        );
    }
    if let Some(field) = large_refactorings::delegate_name(db, position) {
        offer(
            "delegate",
            "Keep an object of the superclass in a field instead of extending it".to_owned(),
            "refactor.rewrite",
            Some(field),
            true,
        );
    }
    let is_type = ast::TypeDecl::can_cast(kind);
    let is_member = kind == SyntaxKind::METHOD_DECL || is_field(&declaration);
    if is_type || is_member {
        if let Some((title, name)) =
            move_refactoring::move_info(db, position).and_then(|i| move_offer(db, position, i))
        {
            offer("move", title, "refactor.move", Some(name), true);
        }
    }
    if is_member && owner_kind != Some(SyntaxKind::INTERFACE_DECL) {
        if let Some(info) = hierarchy_refactor::push_down_info(db, position) {
            if info.members.iter().any(|m| m.selected) {
                let title = "Push down to the subclasses".to_owned();
                offer("push_down", title, "refactor.move", None, true);
            }
        }
        if let Some(info) = hierarchy_refactor::pull_up_info(db, position) {
            if let Some(target) = info
                .targets
                .iter()
                .find(|t| t.qualified_name != "java.lang.Object")
                .filter(|_| info.members.iter().any(|m| m.selected))
            {
                offer(
                    "pull_up",
                    "Pull up to a supertype, only its signature with `abstract` before the name"
                        .to_owned(),
                    "refactor.move",
                    Some(target.name.clone()),
                    false,
                );
            }
        }
    }
    if kind == SyntaxKind::CLASS_DECL {
        if let Some(info) = hierarchy_refactor::extract_superclass::info(db, position) {
            offer(
                "extract_superclass",
                "Extract a superclass, with some members as in `Base(id, abstract total)`"
                    .to_owned(),
                "refactor.extract",
                Some(info.suggested_name),
                false,
            );
        }
    }
    if is_type || is_method || is_field(&declaration) {
        let title = "Delete, if nothing uses it".to_owned();
        offer("delete", title, "refactor.rewrite", None, true);
    }
    offers
}

/// What the refactoring `id` changes, told `name`; or why it can't be done.
pub(crate) fn change(
    db: &dyn Db,
    position: FilePosition,
    id: &str,
    name: Option<&str>,
) -> Result<NamedChange, String> {
    let name = name.unwrap_or_default().trim();
    let edit = match id {
        "delete" => return delete(db, position),
        "signature" => change_signature::change_to(db, position, name)?,
        "type_arguments" => {
            let has_diamond = level(db, position).is_none_or(|it| it >= 7);
            large_refactorings::complete_type(db, position, name, has_diamond)?
        }
        "wrap_result" => {
            let has_records = level(db, position).is_none_or(|it| it >= 16);
            large_refactorings::wrap_result(db, position, name, has_records)?
        }
        "factory_method" => large_refactorings::factory(db, position, name)?,
        "name_anonymous" => large_refactorings::name_anonymous(db, position, name)?,
        "delegate" => large_refactorings::delegate(db, position, name)?,
        "change_type" => type_migration::change(db, position, name)?,
        "parameter_object" => parameter_object(db, position, name)?,
        "invert_boolean" => assists::invert_boolean_edit(db, position, name).map_err(problems)?,
        "move" => {
            let info = move_refactoring::move_info(db, position).ok_or("it can't be moved")?;
            let kind = info.kind;
            let choice = destination(db, position, info, name)?;
            let moved = move_refactoring::move_edit(db, position, &choice, kind);
            complete(db, moved)?
        }
        // Not offered: a client that has moved it asks for the rest.
        "facade" => crate::facade::change(db, position, name)?,
        "push_down" => {
            let members = [own_member(
                hierarchy_refactor::push_down_info(db, position),
                false,
            )?];
            complete(
                db,
                hierarchy_refactor::push_down_edit(db, position, &members),
            )?
        }
        "pull_up" => {
            let info = hierarchy_refactor::pull_up_info(db, position);
            let (is_abstract, wanted) = match name.strip_prefix("abstract ") {
                Some(rest) => (true, rest.trim()),
                None => (false, name),
            };
            let target = info
                .iter()
                .flat_map(|info| &info.targets)
                .find(|t| t.name == wanted || t.id == wanted || t.qualified_name == wanted)
                .ok_or_else(|| format!("`{wanted}` is no supertype of it in the project"))?;
            let members = [own_member(info.clone(), is_abstract)?];
            hierarchy_refactor::pull_up_edit(db, position, &target.id, &members)
                .map_err(|all| all.join("; "))?
        }
        "extract_superclass" => extract_superclass(db, position, name)?,
        _ => return Err(format!("there is no refactoring `{id}`")),
    };
    if !matches!(id, "facade" | "change_type") {
        // Another type in a signature may be wanted before the code around it has it.
        let is_meant = |code| {
            id == "signature"
                && matches!(
                    code,
                    DiagnosticCode::TypeMismatch
                        | DiagnosticCode::ArgumentMismatch
                        | DiagnosticCode::UnresolvedType
                        | DiagnosticCode::UnhandledException
                        | DiagnosticCode::MissingReturn
                )
        };
        trial::refuse_broken(db, &edit, files_with_uses(db, position), is_meant)?;
    }
    Ok(NamedChange::Edit(edit))
}

/// The version of Java that a file is written in, if it is known.
fn level(db: &dyn Db, position: FilePosition) -> Option<u32> {
    let file = base_db::source_file(db, position.file_id)?;
    ide_diagnostics::language_level(db, file)
}

/// The files that use the declaration at a place.
fn files_with_uses(db: &dyn Db, position: FilePosition) -> Vec<FileId> {
    let file = base_db::source_file(db, position.file_id);
    let definition = file
        .zip(named_at(db, position))
        .and_then(|(file, named)| Semantics::new(db).classify_name(file, &named.name));
    let mut uses = match &definition {
        None | Some(Definition::Local(_)) => Vec::new(),
        Some(definition) => find_references(db, definition),
    };
    if let Some(Definition::Field(field)) = definition {
        for (method, _) in rename::field_accessors(db, field) {
            uses.extend(find_references(db, &Definition::Method(method)));
        }
    }
    uses.into_iter().map(|it| it.file_id).collect()
}

fn capitalized(name: &str) -> String {
    let mut letters = name.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

fn problems(all: Vec<RefactorProblem>) -> String {
    let all: Vec<String> = all.into_iter().map(|p| p.message).collect();
    all.join("; ")
}

/// Refuses a change that would leave uses broken.
fn complete(
    db: &dyn Db,
    change: Result<(SourceChange, Vec<HierarchyWarning>), Vec<String>>,
) -> Result<SourceChange, String> {
    let (change, broken) = change.map_err(|all| all.join("; "))?;
    if broken.is_empty() {
        return Ok(change);
    }
    let told = broken
        .iter()
        .take(3)
        .map(|w| format!("{}: {}", place(db, w.location), w.message));
    Err(told.collect::<Vec<_>>().join("; "))
}

fn place(db: &dyn Db, at: crate::FileRange) -> String {
    let Some(file) = base_db::source_file(db, at.file_id) else {
        return String::new();
    };
    let before = &file.text(db)[..usize::from(at.range.start())];
    format!(
        "{}.java:{}",
        file.name(db),
        before.matches('\n').count() + 1
    )
}

/// `Base(a, b)` as `Base` and its parts.
fn with_parts(text: &str) -> Result<(&str, Option<Vec<&str>>), String> {
    let Some((name, rest)) = text.split_once('(') else {
        return Ok((text, None));
    };
    let inner = rest
        .trim_end()
        .strip_suffix(')')
        .ok_or("the `)` is missing")?;
    let parts = inner.split(',').map(str::trim).filter(|p| !p.is_empty());
    Ok((name.trim(), Some(parts.collect())))
}

fn parameter_object(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
) -> Result<SourceChange, String> {
    let info = change_signature::change_signature_info(db, position).ok_or("it is no method")?;
    let (class, parts) = with_parts(name)?;
    let parameters = match parts {
        Some(parts) => parts.into_iter().map(str::to_owned).collect(),
        None => {
            let plain = info.parameters.iter().filter(|p| !p.ty.ends_with("..."));
            plain.map(|p| p.name.clone()).collect()
        }
    };
    let mut request = IntroduceParameterObjectRequest {
        parameters,
        class_name: class.to_owned(),
        package: None,
        kind: IntroduceParameterObjectKind::Record,
        parameter_name: None,
    };
    let has_records = level(db, position).is_none_or(|it| it >= 16);
    if !has_records {
        request.kind = IntroduceParameterObjectKind::Class;
    }
    change_signature::introduce_parameter_object_edit(db, position, &request).map_err(problems)
}

/// The member at the place that `info` was asked for.
fn own_member(
    info: Option<hierarchy_refactor::HierarchyInfo>,
    make_abstract: bool,
) -> Result<HierarchyChoice, String> {
    let member = info
        .into_iter()
        .flat_map(|info| info.members)
        .find(|m| m.selected);
    let member = member.ok_or("it is no member that could be moved")?;
    if make_abstract && !member.abstractable {
        return Err(format!("`{}` can't be abstract", member.label));
    }
    Ok(HierarchyChoice {
        id: member.id,
        make_abstract,
    })
}

fn extract_superclass(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
) -> Result<SourceChange, String> {
    let info = hierarchy_refactor::extract_superclass::info(db, position)
        .ok_or("only a class that is in no other one can get a superclass this way")?;
    let (class, parts) = with_parts(name)?;
    // `method:total(int)` is called `total`.
    let called = |id: &str| {
        let name = id.split_once(':').map_or(id, |(_, name)| name);
        name.split('(').next().unwrap_or(name).to_owned()
    };
    let (mut members, mut abstracts) = (Vec::new(), Vec::new());
    match parts {
        None => members.extend(info.members.iter().map(|m| m.id.clone())),
        Some(parts) => {
            for part in parts {
                let (is_abstract, wanted) = match part.strip_prefix("abstract ") {
                    Some(rest) => (true, rest.trim()),
                    None => (false, part),
                };
                let found = info.members.iter().filter(|m| called(&m.id) == wanted);
                let ids: Vec<String> = found.map(|m| m.id.clone()).collect();
                if ids.is_empty() {
                    return Err(format!("the class has no member `{wanted}`"));
                }
                if is_abstract {
                    abstracts.extend(ids.iter().cloned());
                }
                members.extend(ids);
            }
        }
    }
    hierarchy_refactor::extract_superclass::edit(db, position, class, None, &members, &abstracts)
        .map_err(problems)
}

fn package_of(db: &dyn Db, position: FilePosition) -> String {
    let file = base_db::source_file(db, position.file_id);
    file.and_then(|file| {
        let unit = ast::CompilationUnit::cast(base_db::parse(db, file).syntax_node())?;
        Some(unit.package()?.name()?.text().to_string())
    })
    .unwrap_or_default()
}

/// How a move is told where to go, and the place that shows how that is written.
fn move_offer(db: &dyn Db, position: FilePosition, info: MoveInfo) -> Option<(String, String)> {
    let own_file = info.destinations.iter().find(|d| d.kind == "newFile");
    Some(match info.kind {
        MoveKind::Type => match own_file {
            Some(own) => (
                "Move to a file of its own, or into a class".to_owned(),
                own.name.clone(),
            ),
            None => (
                "Move to another package, or into a class".to_owned(),
                package_of(db, position),
            ),
        },
        MoveKind::StaticMember => {
            let owner = info.label.split('(').next()?.rsplit_once('.')?.0;
            ("Move to another class".to_owned(), owner.to_owned())
        }
        MoveKind::InstanceMethod => {
            let to: Vec<String> = info
                .destinations
                .iter()
                .map(|d| format!("`{}`", d.name))
                .collect();
            let first = info.destinations.first()?.name.clone();
            let title = format!("Move to the class of {}", to.join(" or "));
            (title, first)
        }
    })
}

fn destination(
    db: &dyn Db,
    position: FilePosition,
    info: MoveInfo,
    name: &str,
) -> Result<MoveChoice, String> {
    let choice = |kind: &str, id: &str, name: &str| MoveChoice {
        kind: kind.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
    };
    if info.kind == MoveKind::InstanceMethod {
        let to = info.destinations.iter().find(|d| d.name == name);
        let to =
            to.ok_or_else(|| format!("`{name}` is no parameter or field with a class to go to"))?;
        return Ok(choice(&to.kind, &to.id, ""));
    }
    if name.is_empty() {
        return Err("say where to, as the name".to_owned());
    }
    let package = package_of(db, position);
    let class = [
        name.to_owned(),
        format!("{package}.{name}").trim_matches('.').to_owned(),
    ]
    .into_iter()
    .find(|name| move_refactoring::is_source_class(db, position.file_id, name));
    let own = info.label.rsplit('.').next().unwrap_or_default().to_owned();
    if info.kind == MoveKind::StaticMember {
        let class = class.ok_or_else(|| format!("the project has no class `{name}`"))?;
        return Ok(choice("class", &class, ""));
    }
    let own_file = info.destinations.iter().any(|d| d.kind == "newFile");
    if own_file && (name == own || name == format!("{package}.{own}")) {
        return Ok(choice("newFile", "newFile", &own));
    }
    if let Some(class) = class.filter(|class| *class != info.label) {
        return Ok(choice("class", &class, ""));
    }
    if own_file {
        return Err(format!(
            "the project has no class `{name}`; `{own}` moves it to a file of its own"
        ));
    }
    // `a.b.Type` as well as `a.b`.
    let target = name
        .strip_suffix(&own)
        .and_then(|p| p.strip_suffix('.'))
        .unwrap_or(name);
    let is_package = |part: &str| {
        rename::is_valid_identifier(part) && !part.starts_with(|c: char| c.is_uppercase())
    };
    match target.split('.').all(is_package) {
        true => Ok(choice("package", target, "")),
        false => Err(format!("the project has no class or package `{name}`")),
    }
}

fn is_field(declaration: &SyntaxNode) -> bool {
    declaration.kind() == SyntaxKind::VARIABLE_DECLARATOR
        && declaration
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::FIELD_DECL)
}

/// Annotations that nothing reads to call or to fill what they stand on.
const HARMLESS: [&str; 15] = [
    "Override",
    "Deprecated",
    "SuppressWarnings",
    "SafeVarargs",
    "FunctionalInterface",
    "Nullable",
    "NonNull",
    "NotNull",
    "Nonnull",
    "CheckForNull",
    "CheckReturnValue",
    "Contract",
    "VisibleForTesting",
    "Internal",
    "Experimental",
];

/// Something else may read the annotation and use what it stands on.
fn refuse_annotated(node: &SyntaxNode) -> Result<(), String> {
    let modifiers = node.children().find_map(ast::ModifierList::cast);
    for annotation in modifiers.iter().flat_map(|m| m.annotations()) {
        let name = annotation
            .name()
            .map(|n| n.text().to_string())
            .unwrap_or_default();
        let simple = name.rsplit('.').next().unwrap_or_default();
        if !HARMLESS.contains(&simple) {
            return Err(format!(
                "`@{simple}` may mean that something else than Java code uses it"
            ));
        }
    }
    Ok(())
}

/// Deletes the declaration at `position` when nothing uses it.
fn delete(db: &dyn Db, position: FilePosition) -> Result<NamedChange, String> {
    let nothing = "there is no declaration to delete";
    let named = named_at(db, position).ok_or(nothing)?;
    let file = base_db::source_file(db, position.file_id).ok_or(nothing)?;
    let sema = Semantics::new(db);
    let definition = sema.classify_name(file, &named.name).ok_or(nothing)?;
    let mut whole = named.declaration.clone();
    if is_field(&whole) {
        whole = whole.parent().ok_or(nothing)?;
    }
    refuse_annotated(&whole)?;
    let owner = whole.ancestors().skip(1).find_map(ast::TypeDecl::cast);
    match &definition {
        Definition::Method(method) => {
            let data = class_data(db, method.class).ok_or(nothing)?;
            let own = data.methods.get(method.idx as usize).ok_or(nothing)?;
            if own.is_constructor {
                let others = data
                    .methods
                    .iter()
                    .filter(|m| m.is_constructor && !m.flags.contains(Modifiers::SYNTHETIC));
                if others.count() < 2 {
                    return Err("without it the class has a constructor without parameters".into());
                }
                if !navigation::all_subclasses(db, method.class).is_empty() {
                    return Err("a subclass may call it without saying so".into());
                }
            } else {
                if own.flags.is_static() && named.name.text() == "main" {
                    return Err("the program starts there".into());
                }
                let related = rename::method_family(db, *method).len() > 1
                    || !navigation::super_methods(db, *method).is_empty();
                if related {
                    return Err("others override it, or it overrides another".into());
                }
            }
        }
        Definition::Field(_) => {
            if let Some(owner) = &owner {
                refuse_annotated(owner.syntax())
                    .map_err(|why| format!("on the class, {why} the field"))?;
            }
            let value = ast::VariableDeclarator::cast(named.declaration.clone())
                .and_then(|d| d.initializer());
            if value.is_some_and(|v| change_signature::has_side_effects(v.syntax())) {
                return Err("its value may do more than give a value".into());
            }
        }
        Definition::Class(class) => {
            let data = class_data(db, *class).ok_or(nothing)?;
            if data
                .methods
                .iter()
                .any(|m| m.name == "main" && m.flags.is_static())
            {
                return Err("the program may start there".into());
            }
            if data.kind != ClassKind::Annotation {
                let full = data.binary_name.replace(['/', '$'], ".");
                named_in_text(db, &[data.binary_name.replace('/', "."), full])?;
            }
        }
        _ => return Err(nothing.into()),
    }
    refuse_used(db, &definition, position.file_id, whole.text_range())?;
    let text = file.text(db);
    let is_class = matches!(definition, Definition::Class(_));
    let root = base_db::parse(db, file).syntax_node();
    let alone = is_class
        && root
            .children()
            .filter(|n| ast::TypeDecl::can_cast(n.kind()))
            .count()
            == 1
        && owner.is_none();
    if alone {
        return Ok(NamedChange::DeleteFile(position.file_id));
    }
    let names: Vec<TextRange> = whole
        .children()
        .filter(|n| n.kind() == SyntaxKind::VARIABLE_DECLARATOR)
        .map(|n| n.text_range())
        .collect();
    let own = names
        .iter()
        .position(|r| *r == named.declaration.text_range());
    let range = match own {
        Some(own) if names.len() > 1 => assists::list_element_removal(&names, own),
        _ => {
            let range = hierarchy_refactor::member_removal(text, whole.text_range());
            // The last member takes the empty line before it along.
            let before = &text[..usize::from(range.start())];
            let is_last = text[usize::from(range.end())..]
                .trim_start()
                .starts_with('}');
            let empty = is_last && before.ends_with("\n\n");
            let start = range.start() - syntax::TextSize::from(u32::from(empty));
            Some(TextRange::new(start, range.end()))
        }
    };
    let edit = TextEdit::replace(range.ok_or(nothing)?, String::new());
    Ok(NamedChange::Edit(SourceChange::single_file(
        position.file_id,
        vec![edit],
    )))
}

fn refuse_used(
    db: &dyn Db,
    definition: &Definition,
    own_file: FileId,
    own: TextRange,
) -> Result<(), String> {
    let mut uses = find_references(db, definition);
    if let Definition::Field(field) = definition {
        for (method, _) in rename::field_accessors(db, *field) {
            uses.extend(find_references(db, &Definition::Method(method)));
        }
    }
    uses.retain(|u| u.file_id != own_file || !own.contains_range(u.range));
    let Some(first) = uses.first() else {
        return Ok(());
    };
    let first = crate::FileRange {
        file_id: first.file_id,
        range: first.range,
    };
    Err(match uses.len() {
        1 => format!("it is used at {}", place(db, first)),
        n => format!(
            "it is used {n} times, first at {}; `refs` lists them",
            place(db, first)
        ),
    })
}

/// A class can be found by the name in a string.
fn named_in_text(db: &dyn Db, names: &[String]) -> Result<(), String> {
    for (file_id, entry) in base_db::workspace(db).files(db).iter() {
        let text = entry.source.text(db);
        let quoted = |name: &String| text.find(&format!("\"{name}\""));
        if let Some(at) = names.iter().find_map(quoted) {
            let range = TextRange::empty((at as u32).into());
            let at = crate::FileRange { file_id, range };
            return Err(format!("a string names it at {}", place(db, at)));
        }
    }
    Ok(())
}
