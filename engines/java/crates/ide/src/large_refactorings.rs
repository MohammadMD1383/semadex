//! semadex: refactorings that change a declaration together with all code that uses it: a factory
//! method instead of a constructor, a class around a result, a class out of an anonymous one, a
//! field instead of a superclass, type arguments for a raw type.

use base_db::{Db, SourceFile};
use hir::{class_data, ClassId, ClassKind, Definition, MethodId, Modifiers, Semantics, Ty};
use ide_db::{search::find_references, TextEdit};
use ide_diagnostics::DiagnosticCode;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    assists, navigation,
    rename::{self, SourceChange},
    trial::{described, Draft},
    type_migration, FileId, FilePosition,
};

/// The changes of several files.
#[derive(Default)]
struct Edits(FxHashMap<FileId, Vec<TextEdit>>);

impl Edits {
    fn add(&mut self, file_id: FileId, edit: TextEdit) {
        let edits = self.0.entry(file_id).or_default();
        if !edits.contains(&edit) {
            edits.push(edit);
        }
    }

    fn into_change(self) -> SourceChange {
        let mut all: Vec<_> = self.0.into_iter().collect();
        all.sort_by_key(|(file_id, _)| *file_id);
        for (_, edits) in &mut all {
            edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
        }
        SourceChange {
            edits: all,
            ..SourceChange::default()
        }
    }
}

/// A place in the text and what is there.
struct At {
    file: SourceFile,
    root: SyntaxNode,
    node: SyntaxNode,
}

fn node_at(db: &dyn Db, position: FilePosition) -> Option<At> {
    let file = base_db::source_file(db, position.file_id)?;
    let root = base_db::parse(db, file).syntax_node();
    let node = syntax::algo::pick_ident_token(&root, position.offset)?.parent()?;
    Some(At { file, root, node })
}

fn text_of(text: &str, range: TextRange) -> &str {
    &text[usize::from(range.start())..usize::from(range.end())]
}

fn is_name(name: &str) -> Result<(), String> {
    match rename::is_valid_identifier(name) {
        true => Ok(()),
        false => Err(format!("`{name}` is no name for it")),
    }
}

/// `<A, B extends C>` as it is written, and `<A, B>`.
fn type_parameters(list: Option<ast::TypeParamList>) -> (String, String) {
    let Some(list) = list else {
        return Default::default();
    };
    let names = list.type_params().filter_map(|it| it.name());
    let names: Vec<String> = names.map(|it| it.text().to_string()).collect();
    (
        format!("{} ", list.syntax().text()),
        format!("<{}>", names.join(", ")),
    )
}

/// `public`, `protected`, `private` or nothing.
fn visibility(modifiers: Option<ast::ModifierList>) -> &'static str {
    let has = |kind| modifiers.as_ref().is_some_and(|it| it.has(kind));
    match () {
        () if has(SyntaxKind::PUBLIC_KW) => "public ",
        () if has(SyntaxKind::PROTECTED_KW) => "protected ",
        () if has(SyntaxKind::PRIVATE_KW) => "private ",
        () => "",
    }
}

fn names_of(list: Option<ast::ParamList>) -> Vec<String> {
    let params = list.into_iter().flat_map(|it| it.params());
    let names = params.filter_map(|it| it.name());
    names.map(|it| it.text().to_string()).collect()
}

fn inside(list: &SyntaxNode) -> String {
    let text = list.text().to_string();
    let text = text.strip_prefix('(').unwrap_or(&text);
    text.strip_suffix(')').unwrap_or(text).trim().to_owned()
}

fn is_static_place(class: &SyntaxNode) -> bool {
    let decl = ast::TypeDecl::cast(class.clone());
    let own = decl.and_then(|it| it.modifier_list());
    let around = class.ancestors().skip(1).find_map(ast::TypeDecl::cast);
    let Some(around) = around else {
        return true;
    };
    class.kind() != SyntaxKind::CLASS_DECL
        || around.syntax().kind() == SyntaxKind::INTERFACE_DECL
        || own.is_some_and(|it| it.has(SyntaxKind::STATIC_KW))
}

/// The constructor or class whose name is at `position`, as a class and the constructor that a
/// factory method would stand for.
fn constructor(at: &At) -> Option<(ast::TypeDecl, Option<ast::ConstructorDecl>)> {
    let declaration = ast::Name::cast(at.node.clone())?.syntax().parent()?;
    if let Some(own) = ast::ConstructorDecl::cast(declaration.clone()) {
        let class = declaration.ancestors().find_map(ast::TypeDecl::cast)?;
        return Some((class, Some(own)));
    }
    let class = ast::TypeDecl::cast(declaration)?;
    let members = class.body()?.syntax().children();
    let mut all = members.filter_map(ast::ConstructorDecl::cast);
    match (all.next(), all.next()) {
        (_, Some(_)) => None,
        (only, None) => Some((class, only)),
    }
}

pub(crate) fn has_factory(db: &dyn Db, position: FilePosition) -> bool {
    let place = node_at(db, position).and_then(|at| constructor(&at));
    place.is_some_and(|(class, _)| {
        let kind = class.syntax().kind();
        let is_abstract = class
            .modifier_list()
            .is_some_and(|it| it.has(SyntaxKind::ABSTRACT_KW));
        matches!(kind, SyntaxKind::CLASS_DECL | SyntaxKind::RECORD_DECL)
            && !is_abstract
            && is_static_place(class.syntax())
    })
}

/// `Item.create(1)` for `new Item(1)`.
pub(crate) fn factory(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
) -> Result<SourceChange, String> {
    is_name(name)?;
    let at = node_at(db, position).ok_or("it is no constructor")?;
    let (class, own) =
        constructor(&at).ok_or("say which constructor: put the place on its name")?;
    if !has_factory(db, position) {
        return Err("an object of it can't be created in a static method".to_owned());
    }
    let sema = Semantics::new(db);
    let id = sema.class_of_decl(at.file, &class);
    let id = id.ok_or("a class in a method has no static method")?;
    let data = class_data(db, id).ok_or("the class isn't found")?;
    let class_name = data.name.to_string();
    let is_record = class.syntax().kind() == SyntaxKind::RECORD_DECL;
    let compact = own.as_ref().is_some_and(|it| it.param_list().is_none());
    let list = match &own {
        Some(own) if !compact => own.param_list(),
        _ if is_record => class.record_components(),
        _ => None,
    };
    if own
        .as_ref()
        .is_some_and(|it| it.type_param_list().is_some())
    {
        return Err("the constructor has type parameters of its own".to_owned());
    }
    let own_id = own
        .as_ref()
        .and_then(|own| sema.method_of_decl(at.file, own.syntax()));
    let names = names_of(list.clone());
    if data
        .methods
        .iter()
        .any(|it| !it.is_constructor && it.name == name && it.params.len() == names.len())
    {
        return Err(format!("the class has a method `{name}` like that"));
    }
    let text = at.file.text(db);
    let indent = indent(text, class.syntax()) + "    ";
    let (declared, arguments) = type_parameters(class.type_param_list());
    let diamond = if arguments.is_empty() { "" } else { "<>" };
    let shown = match &own {
        Some(own) => visibility(own.modifier_list()),
        None => visibility(class.modifier_list()),
    };
    let throws = own.as_ref().and_then(|it| it.throws_clause());
    let throws = throws.map_or(String::new(), |it| format!(" {}", it.syntax().text()));
    let method = format!(
        "{indent}{shown}static {declared}{class_name}{arguments} {name}({}){throws} {{\n\
         {indent}    return new {class_name}{diamond}({});\n{indent}}}\n",
        list.as_ref()
            .map_or(String::new(), |it| inside(it.syntax())),
        names.join(", "),
    );
    let mut edits = Edits::default();
    let mut stays_visible = !navigation::all_subclasses(db, id).is_empty();
    for found in find_references(db, &Definition::Class(id)) {
        let Some(file) = base_db::source_file(db, found.file_id) else {
            continue;
        };
        let root = base_db::parse(db, file).syntax_node();
        let Some(ty) = type_around(&root, found.range) else {
            // `Item::new`, whose `Item` could be a variable as well.
            let token = root.token_at_offset(found.range.start()).right_biased();
            let around = token.into_iter().flat_map(|it| it.parent_ancestors());
            let reference = around
                .take_while(|it| {
                    ast::NameRef::can_cast(it.kind()) || ast::Expr::can_cast(it.kind())
                })
                .find_map(ast::MethodRef::cast);
            if let Some(reference) = reference {
                if let Some(edit) = instead_of_new(&sema, file, &reference, own_id, name) {
                    edits.add(found.file_id, edit);
                }
            }
            continue;
        };
        let Some(parent) = ty.syntax().parent() else {
            continue;
        };
        let plain = ty.syntax().text().to_string();
        let given = match &ty {
            ast::Type::ClassType(it) => it.type_arg_list(),
            _ => None,
        };
        let given = given.map(|it| it.syntax().text().to_string());
        let class_text = match &given {
            Some(given) => plain.strip_suffix(given.as_str()).unwrap_or(&plain),
            None => &plain,
        };
        let given = given.filter(|it| it != "<>").unwrap_or_default();
        if let Some(new) = ast::NewExpr::cast(parent.clone()) {
            let Some(list) = new.arg_list() else {
                continue;
            };
            if let Some(own_id) = own_id {
                let called = sema
                    .body_of(file, &parent)
                    .and_then(|body| {
                        let inferred = sema.infer(body);
                        inferred.call_info(list.syntax().text_range()).cloned()
                    })
                    .and_then(|call| call.chosen);
                if called.is_some_and(|it| it != own_id) {
                    continue;
                }
                if called.is_none()
                    && data.methods.iter().filter(|it| it.is_constructor).count() > 1
                {
                    stays_visible = true;
                    continue;
                }
            }
            if new.body().is_some() {
                stays_visible = true;
                continue;
            }
            let range = TextRange::new(
                parent.text_range().start(),
                list.syntax().text_range().start(),
            );
            let call = format!("{class_text}.{given}{name}");
            edits.add(found.file_id, TextEdit::replace(range, call));
        } else if let Some(reference) = ast::MethodRef::cast(parent.clone()) {
            if let Some(edit) = instead_of_new(&sema, file, &reference, own_id, name) {
                edits.add(found.file_id, edit);
            }
        }
    }
    match &own {
        Some(own) => {
            if !stays_visible && !is_record {
                if let Some(edit) = made_private(own) {
                    edits.add(position.file_id, edit);
                }
            }
            let end = own.syntax().text_range().end();
            let text = format!("\n\n{}", method.trim_end());
            edits.add(position.file_id, TextEdit::insert(end, text));
        }
        None => {
            let mut members = Vec::new();
            if !stays_visible && !is_record {
                members.push(vec![format!("private {class_name}() {{}}")]);
            }
            let unindented = method.lines();
            let unindented = unindented.map(|it| it.strip_prefix(&*indent).unwrap_or(it));
            members.push(unindented.map(str::to_owned).collect());
            let edit = assists::insert_members_in(text, &class, &members);
            edits.add(position.file_id, edit.ok_or("the class has no body")?);
        }
    }
    Ok(edits.into_change())
}

/// `Item::create` for `Item::new`, if that is the constructor `own`.
fn instead_of_new(
    sema: &Semantics<'_>,
    file: SourceFile,
    reference: &ast::MethodRef,
    own: Option<MethodId>,
    name: &str,
) -> Option<TextEdit> {
    if !reference.is_constructor() {
        return None;
    }
    let target = sema.constructor_ref_target(file, reference.syntax());
    if let (Some(Definition::Method(target)), Some(own)) = (&target, own) {
        if *target != own {
            return None;
        }
    }
    let tokens = reference.syntax().children_with_tokens();
    let tokens = tokens.filter_map(|it| it.into_token());
    let new = tokens.filter(|it| it.kind() == SyntaxKind::NEW_KW).last()?;
    Some(TextEdit::replace(new.text_range(), name))
}

fn made_private(own: &ast::ConstructorDecl) -> Option<TextEdit> {
    let list = own.modifier_list();
    let keywords = list.iter().flat_map(|it| it.keywords().collect::<Vec<_>>());
    let mut written = keywords.filter(|it| {
        matches!(
            it.kind(),
            SyntaxKind::PUBLIC_KW | SyntaxKind::PROTECTED_KW | SyntaxKind::PRIVATE_KW
        )
    });
    if let Some(written) = written.next() {
        return (written.kind() != SyntaxKind::PRIVATE_KW)
            .then(|| TextEdit::replace(written.text_range(), "private"));
    }
    let start = own.name()?.syntax().text_range().start();
    Some(TextEdit::insert(start, "private "))
}

fn indent(text: &str, node: &SyntaxNode) -> String {
    let start = usize::from(
        node.children()
            .find_map(ast::Name::cast)
            .map_or(node.text_range(), |it| it.syntax().text_range())
            .start(),
    );
    let line = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let blank = text[line..].chars().take_while(|c| c.is_whitespace());
    blank.collect()
}

/// The whole type that a name at `range` is the class of: `shop.Item<String>`.
fn type_around(root: &SyntaxNode, range: TextRange) -> Option<ast::Type> {
    let token = root.token_at_offset(range.start()).right_biased()?;
    let mut ancestors = token.parent_ancestors().filter_map(ast::ClassType::cast);
    let ty = ancestors.next()?;
    // `Outer` of `Outer.Item` is another class.
    let own = ty.name_ref()?.syntax().text_range() == range;
    own.then(|| ast::Type::cast(ty.syntax().clone())).flatten()
}

/// Whether what `return` in `node` gives is given by `method`.
fn returns_from(node: &SyntaxNode, method: &SyntaxNode) -> bool {
    let owner = node.ancestors().find(|it| {
        matches!(
            it.kind(),
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL
        )
    });
    owner.as_ref() == Some(method)
}

fn result_method(db: &dyn Db, position: FilePosition) -> Option<(At, ast::MethodDecl)> {
    let at = node_at(db, position)?;
    let name = ast::Name::cast(at.node.clone())?;
    let method = ast::MethodDecl::cast(name.syntax().parent()?)?;
    let ty = method.return_type()?;
    let is_void = ty.syntax().text() == "void";
    (!is_void).then_some((at, method))
}

/// The name of a class for what the method at `position` gives.
pub(crate) fn result_class(db: &dyn Db, position: FilePosition) -> Option<String> {
    let (_, method) = result_method(db, position)?;
    let name = method.name()?.text().to_string();
    let name = name
        .strip_prefix("get")
        .filter(|it| it.starts_with(|c: char| c.is_uppercase()))
        .map_or(name.clone(), str::to_owned);
    let mut letters = name.chars();
    let first = letters.next()?.to_ascii_uppercase();
    Some(format!("{first}{}Result", letters.as_str()))
}

/// The result of a method in an object: `new TotalResult(1)` and `total().value()`.
pub(crate) fn wrap_result(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
    has_records: bool,
) -> Result<SourceChange, String> {
    let (class_name, field) = match name.split_once('(') {
        Some((class, rest)) => (class.trim(), rest.trim_end_matches(')').trim()),
        None => (name, "value"),
    };
    is_name(class_name)?;
    is_name(field)?;
    let (at, method) = result_method(db, position).ok_or("it is no method with a result")?;
    let sema = Semantics::new(db);
    let own = sema.method_of_decl(at.file, method.syntax());
    let own = own.ok_or("a method in a local class can't be changed this way")?;
    if method.extra_dims() > 0 {
        return Err("the result has `[]` behind the parameters".to_owned());
    }
    let result = hir::method_sig(db, own).ret.clone();
    let mut parameters = Vec::new();
    collect_parameters(db, &result, &mut parameters);
    let list = match parameters.is_empty() {
        true => String::new(),
        false => format!("<{}>", parameters.join(", ")),
    };
    let family = rename::method_family(db, own);
    let mut declarations = Vec::new();
    for member in &family {
        let source = Definition::Method(*member).source(db);
        let source = source.ok_or("it overrides a method of a library")?;
        declarations.push((*member, source));
    }
    let mut edits = Edits::default();
    let new_type = format!("{class_name}{list}");
    let diamond = if list.is_empty() { "" } else { "<>" };
    for (_, source) in &declarations {
        let file_id = source.file.file_id(db);
        let root = base_db::parse(db, source.file).syntax_node();
        let node = match root.covering_element(source.full_range) {
            syntax::SyntaxElement::Node(node) => node,
            syntax::SyntaxElement::Token(_) => return Err("an override isn't found".to_owned()),
        };
        let decl = node.ancestors().find_map(ast::MethodDecl::cast);
        let decl = decl.ok_or("an override isn't found")?;
        let ty = decl.return_type().ok_or("an override has no type")?;
        edits.add(
            file_id,
            TextEdit::replace(ty.syntax().text_range(), new_type.clone()),
        );
        let returns = decl
            .syntax()
            .descendants()
            .filter_map(ast::ReturnStmt::cast);
        for value in returns
            .filter(|it| returns_from(it.syntax(), decl.syntax()))
            .filter_map(|it| it.expr())
        {
            if calls_family(&sema, source.file, &value, &family) {
                continue;
            }
            let range = value.syntax().text_range();
            let open = format!("new {class_name}{diamond}(");
            edits.add(file_id, TextEdit::insert(range.start(), open));
            edits.add(file_id, TextEdit::insert(range.end(), ")"));
        }
    }
    let getter = match has_records {
        true => format!("{field}()"),
        false => format!("get{}()", capitalized(field)),
    };
    for found in find_references(db, &Definition::Method(own)) {
        let Some(file) = base_db::source_file(db, found.file_id) else {
            continue;
        };
        let root = base_db::parse(db, file).syntax_node();
        let token = root.token_at_offset(found.range.start()).right_biased();
        let name = token.and_then(|it| it.parent());
        let Some(call) = name.and_then(|it| it.parent()) else {
            continue;
        };
        if call.kind() == SyntaxKind::METHOD_REF {
            return Err("a method reference to it has the result as it is".to_owned());
        }
        let Some(parent) = call
            .parent()
            .filter(|_| call.kind() == SyntaxKind::METHOD_CALL)
        else {
            continue;
        };
        let handed_on = parent.kind() == SyntaxKind::RETURN_STMT
            && declarations.iter().any(|(_, it)| {
                it.file == file && it.full_range.contains_range(parent.text_range())
            })
            && parent
                .ancestors()
                .find(|it| matches!(it.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL))
                .is_some_and(|it| {
                    declarations
                        .iter()
                        .any(|(_, own)| own.file == file && own.full_range == it.text_range())
                });
        if parent.kind() == SyntaxKind::EXPR_STMT || handed_on {
            continue;
        }
        let end = call.text_range().end();
        edits.add(found.file_id, TextEdit::insert(end, format!(".{getter}")));
    }
    // All that override the topmost one inherit its classes, so they can name the new one.
    let above_all = |it: &&(MethodId, hir::DeclSource)| {
        family
            .iter()
            .all(|own| own.class == it.0.class || hir::is_subclass_of(db, own.class, it.0.class))
    };
    let topmost = declarations
        .iter()
        .find(above_all)
        .unwrap_or(&declarations[0]);
    let top_file = topmost.1.file;
    let top_root = base_db::parse(db, top_file).syntax_node();
    let top_node = match top_root.covering_element(topmost.1.full_range) {
        syntax::SyntaxElement::Node(node) => node,
        syntax::SyntaxElement::Token(_) => return Err("the method isn't found again".to_owned()),
    };
    let method = top_node.ancestors().find_map(ast::MethodDecl::cast);
    let method = method.ok_or("the method isn't found again")?;
    let mut classes = method.syntax().ancestors().filter_map(ast::TypeDecl::cast);
    // An inner class can't have a static one in older versions of Java.
    let class = match has_records || family.len() > 1 {
        true => classes.next(),
        false => classes.last(),
    };
    let class = class.ok_or("the method is in no class")?;
    let shown = visibility(method.modifier_list());
    let in_interface = class.syntax().kind() == SyntaxKind::INTERFACE_DECL;
    let shown = if in_interface { "" } else { shown };
    let ty = method
        .return_type()
        .map(|it| it.syntax().text().to_string());
    let ty = ty.unwrap_or_default();
    let member: Vec<String> = match has_records {
        true => vec![format!("{shown}record {new_type}({ty} {field}) {{}}")],
        false => {
            let word = if in_interface { "" } else { "static " };
            vec![
                format!("{shown}{word}final class {new_type} {{"),
                format!("    private final {ty} {field};"),
                String::new(),
                format!("    public {class_name}({ty} {field}) {{"),
                format!("        this.{field} = {field};"),
                "    }".to_owned(),
                String::new(),
                format!("    public {ty} {getter} {{"),
                format!("        return {field};"),
                "    }".to_owned(),
                "}".to_owned(),
            ]
        }
    };
    let edit = assists::insert_members_in(top_file.text(db), &class, &[member]);
    edits.add(top_file.file_id(db), edit.ok_or("the class has no body")?);
    Ok(edits.into_change())
}

fn capitalized(name: &str) -> String {
    let mut letters = name.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

fn calls_family(
    sema: &Semantics<'_>,
    file: SourceFile,
    value: &ast::Expr,
    family: &[MethodId],
) -> bool {
    let ast::Expr::MethodCall(call) = value else {
        return false;
    };
    let name = call.name_ref();
    let called = name.and_then(|name| sema.classify_name_ref(file, &name));
    matches!(called, Some(Definition::Method(it)) if family.contains(&it))
}

/// The names of the type parameters in a type.
fn collect_parameters(db: &dyn Db, ty: &Ty, into: &mut Vec<String>) {
    match ty {
        Ty::TypeParam(id) => {
            let name = hir::type_param_name(db, *id);
            if !into.contains(&name) {
                into.push(name);
            }
        }
        Ty::Class(_, arguments) => {
            for argument in arguments.iter() {
                collect_parameters(db, argument, into);
            }
        }
        Ty::Array(element) => collect_parameters(db, element, into),
        Ty::Wildcard(_) => collect_parameters_of_wildcard(db, ty, into),
        _ => {}
    }
}

fn collect_parameters_of_wildcard(db: &dyn Db, ty: &Ty, into: &mut Vec<String>) {
    match ty {
        Ty::Wildcard(hir::Wildcard::Extends(bound) | hir::Wildcard::Super(bound)) => {
            collect_parameters(db, bound, into);
        }
        _ => {}
    }
}

fn anonymous(at: &At) -> Option<ast::NewExpr> {
    let around = at
        .node
        .ancestors()
        .take_while(|it| !matches!(it.kind(), SyntaxKind::CLASS_BODY | SyntaxKind::ARG_LIST));
    let new = around.filter_map(ast::NewExpr::cast).next()?;
    new.body().map(|_| new)
}

/// The name of a class for the anonymous one at `position`.
pub(crate) fn anonymous_name(db: &dyn Db, position: FilePosition) -> Option<String> {
    let new = anonymous(&node_at(db, position)?)?;
    let ast::Type::ClassType(ty) = new.ty()? else {
        return None;
    };
    let name = ty.name_ref()?.text().to_string();
    Some(match name.as_str() {
        "Object" => "Helper".to_owned(),
        _ => format!("My{name}"),
    })
}

struct Captured {
    name: String,
    ty: String,
}

/// `new Runnable() { … }` as a class with a name.
pub(crate) fn name_anonymous(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
) -> Result<SourceChange, String> {
    is_name(name)?;
    let at = node_at(db, position).ok_or("it is no anonymous class")?;
    let new = anonymous(&at).ok_or("it is no anonymous class")?;
    let text = at.file.text(db);
    let sema = Semantics::new(db);
    let body = new.body().ok_or("it is no anonymous class")?;
    let class = sema.anonymous_class_of_body(at.file, body.syntax());
    let class = class.ok_or("the anonymous class isn't found")?;
    let around = new
        .syntax()
        .ancestors()
        .skip(1)
        .find_map(ast::TypeDecl::cast);
    let around = around.ok_or("it is in no class")?;
    let in_nested = new.syntax().ancestors().skip(1);
    let mut in_nested = in_nested.take_while(|it| it != around.syntax());
    if in_nested.any(|it| {
        it.kind() == SyntaxKind::CLASS_BODY
            && it
                .parent()
                .is_some_and(|it| it.kind() != around.syntax().kind())
    }) {
        return Err("it is inside of another anonymous class".to_owned());
    }
    let outer = sema.class_of_decl(at.file, &around);
    let outer = outer.ok_or("a class in a method isn't changed")?;
    let base = new.ty().ok_or("it has no type")?;
    let base_class = match sema.resolve_type(at.file, &base) {
        Ty::Class(class, _) => class,
        _ => return Err("its type isn't found".to_owned()),
    };
    let is_diamond = base.syntax().text().to_string().ends_with("<>");
    let platform = hir::Platform::of_file(db, at.file);
    let base_text = match is_diamond {
        false => base.syntax().text().to_string(),
        true => {
            let found = hir::find_super(db, platform, &Ty::class(class), base_class);
            let found = found.filter(|it| !it.contains_unknown() && !it.type_args().is_empty());
            found.ok_or("what `<>` stands for isn't known")?.display(db)
        }
    };
    let is_interface = class_data(db, base_class)
        .is_some_and(|it| matches!(it.kind, ClassKind::Interface | ClassKind::Annotation));

    let mut captured: Vec<Captured> = Vec::new();
    let mut needs_outer = false;
    let own_range = new.syntax().text_range();
    let is_own = |id: ClassId| id == class || hir::is_subclass_of(db, class, id);
    for node in body.syntax().descendants() {
        if node.kind() == SyntaxKind::THIS_EXPR || node.kind() == SyntaxKind::SUPER_EXPR {
            let qualifier = match ast::ThisExpr::cast(node.clone()) {
                Some(it) => it.qualifier(),
                None => ast::SuperExpr::cast(node.clone()).and_then(|it| it.qualifier()),
            };
            needs_outer |= qualifier.is_some();
        }
        let Some(name_ref) = ast::NameRef::cast(node.clone()) else {
            continue;
        };
        let Some(meaning) = sema.classify_name_ref(at.file, &name_ref) else {
            continue;
        };
        let parent = name_ref.syntax().parent();
        let is_bare = match parent.as_ref().map(|it| it.kind()) {
            Some(SyntaxKind::NAME_EXPR) => true,
            Some(SyntaxKind::METHOD_CALL) => parent
                .clone()
                .and_then(ast::MethodCall::cast)
                .is_some_and(|it| it.receiver().is_none()),
            _ => false,
        };
        match meaning {
            Definition::Local(local) => {
                let data = sema.infer(local.body).local(local.id).clone();
                if own_range.contains_range(data.decl_range) {
                    continue;
                }
                let called = data.name.to_string();
                if captured.iter().any(|it| it.name == called) {
                    continue;
                }
                let written = at
                    .root
                    .token_at_offset(data.decl_range.start())
                    .right_biased()
                    .and_then(|it| it.parent())
                    .and_then(ast::Name::cast)
                    .and_then(|it| {
                        let varargs = it.syntax().parent().and_then(ast::Param::cast);
                        let varargs = varargs.is_some_and(|it| it.is_varargs());
                        let ty = type_migration::written_type(&it)?;
                        let ty = ty.syntax().text().to_string();
                        (!varargs && ty != "var").then_some(ty)
                    });
                if data.ty.contains_unknown() && written.is_none() {
                    return Err(format!("the type of `{called}` isn't known"));
                }
                captured.push(Captured {
                    ty: written.unwrap_or_else(|| data.ty.display(db)),
                    name: called,
                });
            }
            Definition::Field(field) if is_bare => {
                let is_static = hir::field_flags(db, field).is_some_and(|it| it.is_static());
                needs_outer |= !is_static && !is_own(field.class);
            }
            Definition::Method(method) if is_bare => {
                let is_static = hir::method_flags(db, method).is_some_and(|it| it.is_static());
                needs_outer |= !is_static && !is_own(method.class);
            }
            Definition::Class(used) => {
                let data = class_data(db, used);
                let inner = data.is_some_and(|it| {
                    it.kind == ClassKind::Class && !it.flags.is_static() && it.outer.is_some()
                });
                let is_new = parent
                    .as_ref()
                    .and_then(|it| it.parent())
                    .is_some_and(|it| it.kind() == SyntaxKind::NEW_EXPR);
                needs_outer |= inner && is_new;
            }
            Definition::TypeParam(parameter) => match parameter.owner {
                hir::GenericOwner::Class(owner) if owner == outer => needs_outer = true,
                hir::GenericOwner::Method(method) if method.class == class => {}
                _ => return Err("it uses a type parameter of the method around it".to_owned()),
            },
            _ => {}
        }
    }
    // The type itself can name a type parameter, too.
    for node in new.syntax().descendants() {
        if body.syntax().text_range().contains_range(node.text_range()) {
            continue;
        }
        let name_ref = ast::NameRef::cast(node);
        let meaning = name_ref.and_then(|it| sema.classify_name_ref(at.file, &it));
        if let Some(Definition::TypeParam(parameter)) = meaning {
            match parameter.owner {
                hir::GenericOwner::Class(_) => needs_outer = true,
                hir::GenericOwner::Method(_) => {
                    return Err("it uses a type parameter of the method around it".to_owned())
                }
            }
        }
    }
    let taken: Vec<String> = body
        .syntax()
        .children()
        .filter_map(ast::FieldDecl::cast)
        .flat_map(|it| it.declarators().collect::<Vec<_>>())
        .filter_map(|it| it.name())
        .map(|it| it.text().to_string())
        .collect();
    if let Some(it) = captured.iter().find(|it| taken.contains(&it.name)) {
        return Err(format!("it has a field `{}` and uses another one", it.name));
    }

    let outer_is_inner = !is_static_place(around.syntax());
    let shown = match around.syntax().kind() {
        SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL => "",
        _ if needs_outer || outer_is_inner => "private ",
        _ => "private static ",
    };
    let relation = if is_interface {
        "implements"
    } else {
        "extends"
    };
    let extends = match base_text.as_str() {
        "Object" => String::new(),
        _ => format!(" {relation} {base_text}"),
    };
    let mut lines = vec![format!("{shown}class {name}{extends} {{")];
    for it in &captured {
        lines.push(format!("    private final {} {};", it.ty, it.name));
    }
    let given: Vec<ast::Expr> = new
        .arg_list()
        .into_iter()
        .flat_map(|it| it.args())
        .collect();
    let mut arguments: Vec<String> = Vec::new();
    let mut parameters: Vec<String> = Vec::new();
    let mut handed: Vec<String> = Vec::new();
    for (index, value) in given.iter().enumerate() {
        let list = new.arg_list().ok_or("it has no arguments")?;
        let called = sema.body_of(at.file, new.syntax()).and_then(|body| {
            let inferred = sema.infer(body);
            inferred.call_info(list.syntax().text_range())?.chosen
        });
        let called = called.ok_or("which constructor it calls isn't known")?;
        let signature = hir::method_sig(db, called);
        let names = hir::method_param_names(db, called);
        let ty = signature.params.get(index).filter(|_| !signature.varargs);
        let ty = ty.ok_or("the constructor takes any number of arguments")?;
        let mut parameter = names
            .get(index)
            .and_then(|it| it.as_ref().map(|it| it.to_string()))
            .filter(|it| rename::is_valid_identifier(it))
            .unwrap_or_else(|| format!("argument{}", index + 1));
        while parameters
            .iter()
            .any(|it| it.ends_with(&format!(" {parameter}")))
            || captured.iter().any(|it| it.name == parameter)
        {
            parameter.push('1');
        }
        let ty = match ty {
            Ty::TypeParam(_) => sema
                .type_of_expr(at.file, value)
                .ok_or("the type of an argument isn't known")?,
            other => other.clone(),
        };
        parameters.push(format!("{} {parameter}", ty.display(db)));
        handed.push(parameter);
        arguments.push(value.syntax().text().to_string());
    }
    for it in &captured {
        parameters.push(format!("{} {}", it.ty, it.name));
        arguments.push(it.name.clone());
    }
    if !parameters.is_empty() {
        if !captured.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("    {name}({}) {{", parameters.join(", ")));
        if !handed.is_empty() {
            lines.push(format!("        super({});", handed.join(", ")));
        }
        for it in &captured {
            lines.push(format!("        this.{0} = {0};", it.name));
        }
        lines.push("    }".to_owned());
        lines.push(String::new());
    }
    // The members keep their form, further left.
    let inner = text_of(text, body.syntax().text_range());
    let inner = inner.strip_prefix('{').unwrap_or(inner);
    let inner = inner.strip_suffix('}').unwrap_or(inner);
    let members: Vec<&str> = inner.trim_matches('\n').trim_end().lines().collect();
    let blank = |it: &str| it.len() - it.trim_start().len();
    let filled = members.iter().filter(|it| !it.trim().is_empty());
    let least = filled.map(|it| blank(it)).min().unwrap_or(0);
    let in_text_block = inner.contains("\"\"\"");
    for line in &members {
        lines.push(match line.trim().is_empty() {
            true => String::new(),
            false if in_text_block => format!("    {}", line.trim_end()),
            false => format!("    {}", &line[least..].trim_end()),
        });
    }
    lines.push("}".to_owned());
    let mut edits = Edits::default();
    let call = format!("new {name}({})", arguments.join(", "));
    edits.add(position.file_id, TextEdit::replace(own_range, call));
    let edit = assists::insert_members_in(text, &around, &[lines]);
    edits.add(position.file_id, edit.ok_or("the class has no body")?);
    Ok(edits.into_change())
}

fn superclass(at: &At) -> Option<(ast::ClassDecl, ast::Type)> {
    let name = ast::Name::cast(at.node.clone())?;
    let class = ast::ClassDecl::cast(name.syntax().parent()?)?;
    let decl = ast::TypeDecl::cast(class.syntax().clone())?;
    let extended = decl.extends_clause()?.types().next()?;
    Some((class, extended))
}

/// The name of a field for the superclass of the class at `position`.
pub(crate) fn delegate_name(db: &dyn Db, position: FilePosition) -> Option<String> {
    let at = node_at(db, position)?;
    let (_, ty) = superclass(&at)?;
    let ast::Type::ClassType(ty) = ty else {
        return None;
    };
    let name = ty.name_ref()?.text().to_string();
    let mut letters = name.chars();
    let first = letters.next()?.to_ascii_lowercase();
    let name = format!("{first}{}", letters.as_str());
    Some(match rename::is_valid_identifier(&name) {
        true => name,
        false => "delegate".to_owned(),
    })
}

/// A field with an object of the superclass, instead of being one.
pub(crate) fn delegate(
    db: &dyn Db,
    position: FilePosition,
    field: &str,
) -> Result<SourceChange, String> {
    is_name(field)?;
    let at = node_at(db, position).ok_or("it is no class")?;
    let (class, extended) = superclass(&at).ok_or("it is no class with a superclass")?;
    let decl = ast::TypeDecl::cast(class.syntax().clone()).ok_or("it is no class")?;
    let text = at.file.text(db);
    let sema = Semantics::new(db);
    let own = sema
        .class_of_decl(at.file, &decl)
        .ok_or("it is in a method")?;
    let platform = hir::Platform::of_file(db, at.file);
    let above = sema.resolve_type(at.file, &extended);
    let Ty::Class(super_class, _) = above else {
        return Err("its superclass isn't found".to_owned());
    };
    let super_data = class_data(db, super_class).ok_or("its superclass isn't found")?;
    if super_data.flags.contains(Modifiers::ABSTRACT) {
        return Err(format!("`{}` is abstract", super_data.name));
    }
    let data = class_data(db, own).ok_or("the class isn't found")?;
    if data.fields.iter().any(|it| it.name == field) {
        return Err(format!("the class has a field `{field}`"));
    }
    let object = Ty::object(db, platform).as_class();
    for (index, method) in data.methods.iter().enumerate() {
        if method.is_constructor || method.flags.is_static() {
            continue;
        }
        let id = MethodId {
            class: own,
            idx: index as u32,
        };
        let overridden = navigation::super_methods(db, id);
        let replaces = overridden.iter().any(|it| {
            let is_class =
                class_data(db, it.class).is_some_and(|it| !matches!(it.kind, ClassKind::Interface));
            is_class && Some(it.class) != object
        });
        if replaces {
            return Err(format!(
                "it overrides `{}`, which `{}` may call itself",
                method.name, super_data.name
            ));
        }
    }

    let mut draft = Draft::new(db, FxHashMap::default());
    let file_id = position.file_id;
    let uses = find_references(db, &Definition::Class(own));
    draft.watch(file_id);
    for found in uses {
        draft.watch(found.file_id);
    }
    let super_text = extended.syntax().text().to_string();
    let indent = indent(text, class.syntax()) + "    ";
    let clause = decl.extends_clause().ok_or("it has no superclass")?;
    let clause = clause.syntax().text_range();
    let mut start = usize::from(clause.start());
    start = text[..start].trim_end().len();
    let range = TextRange::new(TextSize::from(start as u32), clause.end());
    draft.edit(file_id, TextEdit::replace(range, ""))?;

    let members: Vec<SyntaxNode> = decl
        .body()
        .into_iter()
        .flat_map(|it| it.syntax().children())
        .collect();
    let constructors: Vec<ast::ConstructorDecl> = members
        .iter()
        .filter_map(|it| ast::ConstructorDecl::cast(it.clone()))
        .collect();
    let value = match constructors.is_empty() {
        true => format!(" = new {super_text}()"),
        false => String::new(),
    };
    for constructor in &constructors {
        let body = constructor.body().ok_or("a constructor has no body")?;
        let call = body.syntax().descendants();
        let call = call.filter_map(ast::ExplicitConstructorCall::cast).next();
        let created = |arguments: &str| format!("this.{field} = new {super_text}{arguments};");
        match call {
            Some(call) if call.is_super() => {
                if matches!(call.target(), Some(ast::Expr::SuperExpr(it)) if it.qualifier().is_some())
                {
                    return Err("a constructor calls `super` of an object".to_owned());
                }
                let list = call.arg_list().ok_or("`super` has no arguments")?;
                let statement = call.syntax().parent().unwrap_or(call.syntax().clone());
                let new = created(&list.syntax().text().to_string());
                let range = match statement.kind() {
                    SyntaxKind::EXPR_STMT => statement.text_range(),
                    _ => call.syntax().text_range(),
                };
                let ends = text_of(text, range).ends_with(';');
                let new = if ends {
                    new
                } else {
                    new.trim_end_matches(';').to_owned()
                };
                draft.edit(file_id, TextEdit::replace(range, new))?;
            }
            Some(_) => {}
            None => {
                let start = body.syntax().text_range().start() + TextSize::from(1);
                let new = format!("\n{indent}    {}", created("()"));
                draft.edit(file_id, TextEdit::insert(start, new))?;
            }
        }
    }
    // `super.total()` is what the object does.
    for node in class.syntax().descendants() {
        let Some(it) = ast::SuperExpr::cast(node.clone()) else {
            continue;
        };
        let around = node
            .ancestors()
            .skip(1)
            .find(|it| it.kind() == SyntaxKind::CLASS_BODY);
        let is_own = around.and_then(|it| it.parent()).as_ref() == Some(class.syntax());
        let is_call = node
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL);
        if is_own && !is_call && it.qualifier().is_none() {
            let range = node.text_range();
            draft.edit(file_id, TextEdit::replace(range, format!("this.{field}")))?;
        }
    }

    let start = decl.body().ok_or("the class has no body")?;
    let start = start.syntax().text_range().start() + TextSize::from(1);
    let declared = format!("\n{indent}private final {super_text} {field}{value};");
    let has_line = text[usize::from(start)..]
        .trim_start_matches([' ', '\t'])
        .starts_with('\n');
    let mut added = declared.clone();
    if !has_line {
        added.push('\n');
    }
    draft.edit(file_id, TextEdit::insert(start, added))?;

    // What the code around it calls tells which methods have to be there.
    let mut given: FxHashSet<String> = FxHashSet::default();
    for name in ["equals", "hashCode", "toString"] {
        let own = data.methods.iter().any(|it| it.name == name);
        let above = hir::lookup_methods(db, platform, &above, name);
        let said = above.iter().any(|it| Some(it.id.class) != object);
        if said && !own {
            if name == "equals" {
                return Err(format!(
                    "`{}` decides what is equal, which a field can't do for it",
                    super_data.name
                ));
            }
            given.insert(name.to_owned());
        }
    }
    let mut waiting: Vec<String> = given.iter().cloned().collect();
    waiting.sort();
    let end = decl.body().and_then(|it| it.syntax().last_token());
    let end = end.ok_or("the class has no body")?.text_range().start();
    let line = text[..usize::from(end)].rfind('\n').map_or(0, |at| at + 1);
    let end = match text[line..usize::from(end)].trim().is_empty() {
        true => TextSize::from(line as u32),
        false => end,
    };
    for _ in 0..40 {
        let mut added = String::new();
        for name in waiting.drain(..) {
            added.push_str(&delegates(db, platform, &above, &name, field, &indent)?);
        }
        if !added.is_empty() {
            draft.edit(file_id, TextEdit::insert(end, added))?;
        }
        let new = draft.new_problems();
        if new.is_empty() {
            return Ok(draft.into_change());
        }
        let mut solved = false;
        for (at_file, problem) in &new {
            let trial_file = base_db::source_file(draft.trial.db(), *at_file);
            let trial_file = trial_file.ok_or("a file is gone")?;
            let told = trial_file.text(draft.trial.db());
            let word = text_of(told, problem.range).to_owned();
            match problem.code {
                DiagnosticCode::UnresolvedMethod
                    if !given.contains(&word)
                        && !hir::lookup_methods(db, platform, &above, &word).is_empty() =>
                {
                    given.insert(word.clone());
                    waiting.push(word);
                    solved = true;
                }
                DiagnosticCode::UnresolvedName | DiagnosticCode::UnresolvedField
                    if at_file == &file_id
                        && hir::lookup_field(db, platform, &above, &word).is_some() =>
                {
                    let start = draft.original(file_id, problem.range.start());
                    let Some(start) = start else {
                        continue;
                    };
                    let edit = TextEdit::insert(start, format!("{field}."));
                    draft.edit(file_id, edit)?;
                    solved = true;
                }
                DiagnosticCode::UnresolvedType => {
                    solved = draft.import(*at_file, problem.range)?;
                }
                _ => {}
            }
            // The other places are no longer right.
            if solved {
                break;
            }
        }
        if !solved {
            let shown = new.iter().take(3);
            let shown: Vec<String> = shown
                .map(|(file_id, it)| described(draft.trial.db(), *file_id, it))
                .collect();
            return Err(format!(
                "code needs it to be a `{}`: {}",
                super_data.name,
                shown.join("; ")
            ));
        }
    }
    Err("too much has to change with it".to_owned())
}

/// Methods called `name` that call those of the object in `field`.
fn delegates(
    db: &dyn Db,
    platform: hir::Platform,
    above: &Ty,
    name: &str,
    field: &str,
    indent: &str,
) -> Result<String, String> {
    let mut added = String::new();
    let mut seen = Vec::new();
    for found in hir::lookup_methods(db, platform, above, name) {
        let flags = hir::method_flags(db, found.id).unwrap_or_default();
        if flags.contains(Modifiers::PRIVATE) {
            continue;
        }
        let signature = hir::method_sig(db, found.id);
        let shown = |ty: &Ty| ty.subst(&found.subst).display(db);
        let types: Vec<String> = signature.params.iter().map(shown).collect();
        if seen.contains(&types) {
            continue;
        }
        let names = hir::method_param_names(db, found.id);
        let names: Vec<String> = (0..types.len())
            .map(|index| {
                let name = names
                    .get(index)
                    .and_then(|it| it.as_ref().map(|it| it.to_string()));
                let name = name.filter(|it| rename::is_valid_identifier(it));
                name.unwrap_or_else(|| format!("argument{}", index + 1))
            })
            .collect();
        let last = types.len();
        let parameters = types
            .iter()
            .zip(&names)
            .enumerate()
            .map(|(index, (ty, name))| match ty.strip_suffix("[]") {
                Some(ty) if signature.varargs && index + 1 == last => format!("{ty}... {name}"),
                _ => format!("{ty} {name}"),
            });
        let parameters: Vec<String> = parameters.collect();
        let owner = hir::GenericOwner::Method(found.id);
        let generic = ide_db::render::type_params_decl(db, owner, signature.n_type_params as usize);
        let generic = match generic.is_empty() {
            true => String::new(),
            false => format!("{} ", generic.trim()),
        };
        let result = shown(&signature.ret);
        let throws: Vec<String> = signature.throws.iter().map(shown).collect();
        let throws = match throws.is_empty() {
            true => String::new(),
            false => format!(" throws {}", throws.join(", ")),
        };
        let word = match () {
            () if flags.contains(Modifiers::PUBLIC) => "public ",
            () if flags.contains(Modifiers::PROTECTED) => "protected ",
            () => "",
        };
        let is_static = if flags.is_static() { "static " } else { "" };
        let on = match flags.is_static() {
            true => class_data(db, found.id.class).map(|it| it.name.to_string()),
            false => Some(field.to_owned()),
        };
        let on = on.unwrap_or_default();
        let of_object = ["toString", "hashCode"].contains(&name) && types.is_empty();
        let first = if of_object {
            format!("\n{indent}@Override")
        } else {
            String::new()
        };
        let gives = if result == "void" { "" } else { "return " };
        added.push_str(&format!(
            "{first}\n{indent}{word}{is_static}{generic}{result} {name}({}){throws} {{\n\
             {indent}    {gives}{on}.{name}({});\n{indent}}}\n",
            parameters.join(", "),
            names.join(", "),
        ));
        seen.push(types);
    }
    Ok(added)
}

/// `List<String>` for a `List` whose code puts strings into it.
pub(crate) fn full_type(db: &dyn Db, position: FilePosition) -> Option<String> {
    let at = node_at(db, position)?;
    let name = ast::Name::cast(at.node.clone())?;
    let written = type_migration::written_type(&name)?;
    let sema = Semantics::new(db);
    let raw = sema.resolve_type(at.file, &written);
    let class = raw.as_class().filter(|_| raw.type_args().is_empty())?;
    let count = class_data(db, class)?.type_params.len();
    if count == 0 {
        return None;
    }
    let platform = hir::Platform::of_file(db, at.file);
    let object = Ty::object(db, platform);
    let own = hir::this_ty(db, class);
    let mut found: Vec<Vec<Ty>> = vec![Vec::new(); count];
    // The type parameter of the class that one of a superclass is.
    let index_of = |ty: &Ty| {
        let Ty::TypeParam(id) = ty else {
            return None;
        };
        let hir::GenericOwner::Class(owner) = id.owner else {
            return None;
        };
        let above = hir::find_super(db, platform, &own, owner)?;
        match above.type_args().get(id.idx as usize)? {
            Ty::TypeParam(it) if it.owner == hir::GenericOwner::Class(class) => {
                Some(it.idx as usize)
            }
            _ => None,
        }
    };
    let definition = sema.classify_name(at.file, &name)?;
    let mut values: Vec<(SourceFile, SyntaxNode)> = Vec::new();
    let declarator = name
        .syntax()
        .parent()
        .and_then(ast::VariableDeclarator::cast);
    values.extend(
        declarator
            .and_then(|it| it.initializer())
            .map(|it| (at.file, it.syntax().clone())),
    );
    for used in find_references(db, &definition) {
        let file = base_db::source_file(db, used.file_id)?;
        let root = base_db::parse(db, file).syntax_node();
        let token = root.token_at_offset(used.range.start()).right_biased()?;
        let around = token.parent()?.parent()?;
        let value = match around.kind() {
            SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL => around,
            _ => continue,
        };
        let Some(parent) = value.parent() else {
            continue;
        };
        if let Some(assign) = ast::AssignExpr::cast(parent.clone()) {
            let into = assign.lhs().is_some_and(|it| *it.syntax() == value);
            let given = assign.rhs().filter(|_| into);
            values.extend(given.map(|it| (file, it.syntax().clone())));
        }
        let Some(call) = ast::MethodCall::cast(parent) else {
            continue;
        };
        if call.receiver().is_none_or(|it| *it.syntax() != value) {
            continue;
        }
        let Some(list) = call.arg_list() else {
            continue;
        };
        let body = sema.body_of(file, call.syntax())?;
        let inferred = sema.infer(body);
        let Some(called) = inferred
            .call_info(list.syntax().text_range())
            .and_then(|it| it.chosen)
        else {
            continue;
        };
        let signature = hir::method_sig(db, called);
        for (value, ty) in list.args().zip(&signature.params) {
            let given = sema.type_of_expr(file, &value);
            if let (Some(index), Some(given)) = (index_of(ty), given) {
                found[index].push(given);
            }
        }
        let cast = call.syntax().parent().and_then(ast::CastExpr::cast);
        let cast = cast.and_then(|it| it.ty());
        if let (Some(index), Some(cast)) = (index_of(&signature.ret), cast) {
            found[index].push(sema.resolve_type(file, &cast));
        }
    }
    for (file, value) in values {
        let given = sema.type_of_expr(file, &ast::Expr::cast(value)?);
        let above = given.and_then(|it| hir::find_super(db, platform, &it, class));
        for (index, ty) in above.iter().flat_map(|it| it.type_args()).enumerate() {
            found.get_mut(index)?.push(ty.clone());
        }
    }
    let mut arguments = Vec::new();
    for all in found {
        let all: Vec<Ty> = all
            .into_iter()
            .filter(|it| *it != Ty::Null)
            .map(|it| it.boxed(db, platform))
            .collect();
        if all
            .iter()
            .any(|it| it.contains_unknown() || it.is_wildcard())
        {
            return None;
        }
        let fits = |it: &&Ty| {
            all.iter()
                .all(|other| hir::is_subtype(db, platform, other, it))
        };
        let most = all.iter().find(fits).filter(|it| **it != object)?;
        if matches!(most, Ty::Intersection(_)) {
            return None;
        }
        arguments.push(most.display(db));
    }
    let text = written.syntax().text().to_string();
    Some(format!("{text}<{}>", arguments.join(", ")))
}

/// Gives a raw type its type arguments.
pub(crate) fn complete_type(
    db: &dyn Db,
    position: FilePosition,
    ty: &str,
    has_diamond: bool,
) -> Result<SourceChange, String> {
    let mut change = type_migration::change(db, position, ty)?;
    let at = node_at(db, position).ok_or("it is no declaration")?;
    let created = at
        .node
        .parent()
        .and_then(ast::VariableDeclarator::cast)
        .and_then(|it| it.initializer());
    let sema = Semantics::new(db);
    let created = match created {
        Some(ast::Expr::NewExpr(it)) => it.ty(),
        _ => None,
    };
    let created = created.filter(|it| {
        let ty = sema.resolve_type(at.file, it);
        let data = ty.as_class().and_then(|it| class_data(db, it));
        !it.syntax().text().to_string().contains('<')
            && data.is_some_and(|it| !it.type_params.is_empty())
    });
    if let Some(created) = created {
        let given = match has_diamond {
            true => "<>".to_owned(),
            false => ty.find('<').map_or(String::new(), |at| ty[at..].to_owned()),
        };
        let edit = TextEdit::insert(created.syntax().text_range().end(), given);
        for (file_id, edits) in &mut change.edits {
            if *file_id == position.file_id && !edits.contains(&edit) {
                edits.push(edit.clone());
                edits.sort_by_key(|it| (it.range.start(), it.range.end()));
            }
        }
    }
    Ok(change)
}
