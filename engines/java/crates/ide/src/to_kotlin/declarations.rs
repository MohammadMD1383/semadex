//! semadex: types and their members as Kotlin.

use hir::{ClassId, Definition, MethodId, Modifiers, PrimitiveType, Ty};
use ide_db::overrides::overridden_methods;
use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken,
};

use super::{
    expressions::Taker,
    facts::{bare, Place},
    library::{self, Member},
    statements::zero,
    types::Shape,
    Converter, Target,
};

/// The call of another constructor of the class that a constructor starts with.
pub(super) fn delegates_to_this(
    constructor: &ast::ConstructorDecl,
) -> Option<ast::ExplicitConstructorCall> {
    explicit_call(constructor).filter(|it| !it.is_super())
}

fn explicit_call(constructor: &ast::ConstructorDecl) -> Option<ast::ExplicitConstructorCall> {
    let body = constructor.body()?;
    body.syntax()
        .descendants()
        .find_map(ast::ExplicitConstructorCall::cast)
}

/// The kind of type that a member stands in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Within {
    Class,
    Interface,
    Enum,
    /// `object : T { … }`, and classes in functions
    Object,
}

/// A getter with its field and perhaps a setter.
struct Accessors {
    property: String,
    getter: ast::MethodDecl,
    setter: Option<ast::MethodDecl>,
}

/// What a class is made of.
struct Class {
    within: Within,
    is_inner: bool,
    /// All of it is static, so that it is an `object` in Kotlin.
    is_object: bool,
    is_final: bool,
    primary: Option<ast::ConstructorDecl>,
    /// Fields that are parameters of the constructor, by the place of the parameter.
    merged: Vec<(Place, ast::VariableDeclarator)>,
    accessors: Vec<(Place, Accessors)>,
}

fn modifiers_of(node: &SyntaxNode) -> Option<ast::ModifierList> {
    node.children().find_map(ast::ModifierList::cast)
}

fn has(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    modifiers_of(node).is_some_and(|it| it.has(kind))
}

impl Converter<'_> {
    /// The comments in front of a declaration.
    fn comments_before(&mut self, node: &SyntaxNode) {
        let tokens = node
            .children_with_tokens()
            .map_while(NodeOrToken::into_token)
            .filter(|it| {
                matches!(
                    it.kind(),
                    SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT
                )
            });
        for token in tokens.collect::<Vec<_>>() {
            if !self.comments.contains(&token.text_range()) {
                let text = self.comment(&token);
                self.line(&text);
            }
        }
    }

    pub(super) fn type_declaration(&mut self, declaration: &ast::TypeDecl) {
        self.comments_before(declaration.syntax());
        let class = self.facts.sema.class_of_decl(self.file, declaration);
        self.within.extend(class);
        match declaration {
            ast::TypeDecl::AnnotationTypeDecl(_) => self.annotation_class(declaration),
            ast::TypeDecl::RecordDecl(_) => self.record(declaration),
            _ => self.class(declaration),
        }
        if class.is_some() {
            self.within.pop();
        }
        for comment in self.left_comments(declaration.syntax()) {
            self.line(&comment);
        }
    }

    fn documentation(&mut self, comment: Option<SyntaxToken>) {
        if let Some(comment) = comment {
            let text = self.comment(&comment);
            self.line(&text);
        }
    }

    // Annotations and modifiers.

    fn annotations(&mut self, node: &SyntaxNode, site: &str) -> Vec<String> {
        let list = modifiers_of(node);
        let annotations: Vec<ast::Annotation> =
            list.into_iter().flat_map(|it| it.annotations()).collect();
        let doc = node
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .find(|it| it.kind() == SyntaxKind::DOC_COMMENT);
        annotations
            .iter()
            .filter_map(|it| self.annotation(it, site, doc.as_ref()))
            .collect()
    }

    fn annotation(
        &mut self,
        annotation: &ast::Annotation,
        site: &str,
        doc: Option<&SyntaxToken>,
    ) -> Option<String> {
        let name = annotation.name()?;
        let segments = name.segments();
        let simple = segments.last()?.as_str();
        let class = name
            .name_ref()
            .and_then(|it| match self.facts.meaning(&it) {
                Some(Definition::Class(class)) => Some(*class),
                _ => None,
            });
        if hir::NullAnnotation::from_name(simple) != hir::NullAnnotation::Unknown {
            return None;
        }
        let args: Vec<ast::AnnotationArg> = annotation
            .arg_list()
            .into_iter()
            .flat_map(|it| it.args())
            .collect();
        match simple {
            "Override" | "FunctionalInterface" | "Serial" => return None,
            "SuppressWarnings" => {
                let text = annotation.syntax().text().to_string();
                let mut names = Vec::new();
                for (java, kotlin) in [
                    ("unchecked", "UNCHECKED_CAST"),
                    ("deprecation", "DEPRECATION"),
                    ("unused", "unused"),
                ] {
                    if text.contains(&format!("\"{java}\"")) {
                        names.push(format!("\"{kotlin}\""));
                    }
                }
                return (!names.is_empty()).then(|| format!("@Suppress({})", names.join(", ")));
            }
            "Deprecated" => {
                let told = doc.and_then(|it| {
                    let text = it.text().to_owned();
                    let told = text.split("@deprecated").nth(1)?.to_owned();
                    let told = told.split("*/").next()?.split("\n * @").next()?.to_owned();
                    let words: Vec<&str> =
                        told.split_whitespace().filter(|it| *it != "*").collect();
                    Some(words.join(" "))
                });
                let told = super::kotlin_doc(&told.unwrap_or_default());
                let told = told.replace(['`', '[', ']'], "");
                let told: String = told.chars().take(120).collect();
                return Some(format!(
                    "@Deprecated({})",
                    super::expressions::quoted(&told, '"')
                ));
            }
            _ => {}
        }
        let site = if site.is_empty() {
            String::new()
        } else {
            format!("{site}:")
        };
        let named = super::path(&segments);
        if args.is_empty() {
            return Some(format!("@{site}{named}"));
        }
        let binary = class.map(|it| self.binary_name(it));
        if binary.as_deref() == Some("java/lang/annotation/Retention") {
            let kind = annotation.syntax().text().to_string();
            let kind = ["SOURCE", "RUNTIME"]
                .into_iter()
                .find(|it| kind.contains(it));
            let kind = kind.unwrap_or("BINARY");
            return Some(format!("@Retention(AnnotationRetention.{kind})"));
        }
        if binary.as_deref() == Some("java/lang/annotation/Target") {
            let text = annotation.syntax().text().to_string();
            let mut kinds: Vec<&str> = Vec::new();
            for word in text.split(|it: char| !it.is_alphanumeric() && it != '_') {
                kinds.extend(match word {
                    "TYPE" => &["CLASS"][..],
                    "METHOD" => &["FUNCTION", "PROPERTY_GETTER", "PROPERTY_SETTER"],
                    "FIELD" => &["FIELD"],
                    "PARAMETER" => &["VALUE_PARAMETER"],
                    "CONSTRUCTOR" => &["CONSTRUCTOR"],
                    "LOCAL_VARIABLE" => &["LOCAL_VARIABLE"],
                    "ANNOTATION_TYPE" => &["ANNOTATION_CLASS"],
                    "TYPE_USE" => &["TYPE"],
                    "TYPE_PARAMETER" => &["TYPE_PARAMETER"],
                    _ => &[],
                });
            }
            let kinds: Vec<String> = kinds
                .iter()
                .map(|it| format!("AnnotationTarget.{it}"))
                .collect();
            return Some(format!("@Target({})", kinds.join(", ")));
        }
        let mut texts = Vec::new();
        for arg in &args {
            let element = arg.name_ref().map(|it| it.text().to_string());
            let is_array = class.is_some_and(|class| {
                let name = element.as_deref().unwrap_or("value");
                hir::methods_named(self.db, class, name)
                    .first()
                    .is_some_and(|idx| {
                        let id = MethodId { class, idx: *idx };
                        matches!(hir::method_sig(self.db, id).ret, Ty::Array(_))
                    })
            });
            let value = match (arg.value_expr(), arg.value_annotation()) {
                (Some(ast::Expr::ArrayInitializer(it)), _) => {
                    let mut values = Vec::new();
                    for child in it.syntax().children() {
                        if let Some(inner) = ast::Annotation::cast(child.clone()) {
                            values.extend(self.annotation(&inner, "", None));
                        } else if let Some(value) = ast::Expr::cast(child) {
                            values.push(self.expr(&value).text);
                        }
                    }
                    match &element {
                        None => values.join(", "),
                        Some(_) => format!("[{}]", values.join(", ")),
                    }
                }
                (Some(value), _) => {
                    let value = self.expr(&value).text;
                    if is_array && element.is_some() {
                        format!("[{value}]")
                    } else {
                        value
                    }
                }
                (None, Some(inner)) => {
                    let inner = self.annotation(&inner, "", None).unwrap_or_default();
                    let inner = inner.trim_start_matches('@').to_owned();
                    if is_array && element.is_some() {
                        format!("[{inner}]")
                    } else {
                        inner
                    }
                }
                _ => continue,
            };
            texts.push(match element {
                Some(name) => format!("{} = {value}", library::escaped(&name)),
                None => value,
            });
        }
        let texts: Vec<String> = texts
            .iter()
            .map(|it| it.replace("[@", "[").replace(", @", ", "))
            .collect();
        Some(format!("@{site}{named}({})", texts.join(", ")))
    }

    /// `private`, `internal`, `protected`, or nothing for all that others see.
    fn visibility(&self, node: &SyntaxNode, name: Option<&ast::Name>) -> &'static str {
        if self.is_for_the_package(node) {
            return self.of_the_package(node, name);
        }
        let Some(modifiers) = modifiers_of(node) else {
            return "";
        };
        let uses = name
            .and_then(|it| self.facts.uses.get(&it.syntax().text_range()))
            .map_or(&[][..], Vec::as_slice);
        let own_body = node
            .ancestors()
            .skip(1)
            .find(|it| it.kind() == SyntaxKind::CLASS_BODY);
        let is_outside = |it: &SyntaxNode| {
            own_body
                .as_ref()
                .is_some_and(|body| !body.text_range().contains_range(it.text_range()))
        };
        if modifiers.has(SyntaxKind::PRIVATE_KW) {
            if node.kind() == SyntaxKind::CONSTRUCTOR_DECL {
                let class = own_body.as_ref().and_then(|it| it.parent());
                let Some(class) = class else {
                    return "private ";
                };
                let made_outside = self.is_made_outside(&class, true);
                return if made_outside {
                    "internal "
                } else {
                    "private "
                };
            }
            return if uses.iter().any(is_outside) {
                if ast::TypeDecl::can_cast(node.kind()) && !self.is_exposed(node, uses) {
                    "private "
                } else if ast::TypeDecl::can_cast(node.kind()) {
                    ""
                } else {
                    "internal "
                }
            } else if ast::TypeDecl::can_cast(node.kind()) && self.is_exposed(node, uses) {
                ""
            } else {
                "private "
            };
        }
        if modifiers.has(SyntaxKind::PROTECTED_KW) {
            let own_class = own_body
                .as_ref()
                .and_then(|it| it.parent())
                .and_then(ast::TypeDecl::cast)
                .and_then(|it| self.facts.sema.class_of_decl(self.file, &it));
            let seen_by_others = uses.iter().filter(|it| is_outside(it)).any(|it| {
                let from = self.facts.sema.enclosing_class(self.file, it);
                !matches!((from, own_class), (Some(from), Some(own))
                    if hir::is_subclass_of(self.db, from, own))
            });
            let is_made = node.kind() == SyntaxKind::CONSTRUCTOR_DECL
                && own_body
                    .as_ref()
                    .and_then(|it| it.parent())
                    .is_some_and(|it| self.is_made_outside(&it, false));
            return if seen_by_others || is_made {
                ""
            } else {
                "protected "
            };
        }
        ""
    }

    /// Whether Java shows a declaration to its package only.
    fn is_for_the_package(&self, node: &SyntaxNode) -> bool {
        let in_interface = node
            .ancestors()
            .skip(1)
            .find_map(ast::TypeDecl::cast)
            .is_some_and(|it| {
                matches!(
                    it,
                    ast::TypeDecl::InterfaceDecl(_) | ast::TypeDecl::AnnotationTypeDecl(_)
                )
            });
        let is_said = [
            SyntaxKind::PUBLIC_KW,
            SyntaxKind::PROTECTED_KW,
            SyntaxKind::PRIVATE_KW,
        ]
        .into_iter()
        .any(|it| has(node, it));
        !is_said && !in_interface
    }

    /// `internal` comes closest to what only the package sees. A method that the package's Java
    /// code calls or overrides keeps its name by staying public.
    fn of_the_package(&self, node: &SyntaxNode, name: Option<&ast::Name>) -> &'static str {
        if self.is_in_a_hidden_class(node) {
            return "";
        }
        match node.kind() {
            SyntaxKind::CONSTRUCTOR_DECL | SyntaxKind::FIELD_DECL => "internal ",
            SyntaxKind::METHOD_DECL => {
                let method = name.and_then(|it| self.facts.sema.classify_name(self.file, it));
                let Some(Definition::Method(method)) = method else {
                    return "";
                };
                let is_open =
                    has(node, SyntaxKind::ABSTRACT_KW) || self.facts.is_overridden(method);
                if is_open || !overridden_methods(self.db, method).methods.is_empty() {
                    ""
                } else {
                    "internal "
                }
            }
            _ => {
                let class = ast::TypeDecl::cast(node.clone()).and_then(|it| self.class_id(&it));
                match class {
                    Some(class) if self.facts.is_hidden(class) => "internal ",
                    _ => "",
                }
            }
        }
    }

    /// Whether a class around a member is `internal` or `private` already.
    fn is_in_a_hidden_class(&self, node: &SyntaxNode) -> bool {
        node.ancestors()
            .skip(1)
            .filter_map(ast::TypeDecl::cast)
            .any(|it| {
                self.class_id(&it)
                    .is_some_and(|it| self.facts.is_hidden(it))
            })
            || node
                .ancestors()
                .skip(1)
                .any(|it| it.kind() == SyntaxKind::BLOCK || it.kind() == SyntaxKind::NEW_EXPR)
    }

    /// `@JvmName`, for Java code that calls a method which is `internal` now.
    fn kept_name(&self, visibility: &str, method: Option<MethodId>, name: &str) -> Option<String> {
        let method = method.filter(|_| visibility == "internal ")?;
        let definition = Definition::Method(method);
        let is_used = ide_db::search::find_references(self.db, &definition)
            .iter()
            .any(|it| it.file_id != self.file.file_id(self.db));
        is_used.then(|| format!("@JvmName(\"{name}\")"))
    }

    /// What tells Kotlin that a declaration may mention classes that its users don't see.
    fn may_expose(&self, node: &SyntaxNode, visibility: &str) -> Option<String> {
        if matches!(visibility, "internal " | "private ") || self.is_in_a_hidden_class(node) {
            return None;
        }
        let of = |ty: Option<ast::Type>| {
            ty.is_some_and(|it| {
                let resolved = self.facts.sema.resolve_type(self.file, &it);
                self.facts.mentions_hidden(&resolved)
            })
        };
        let params =
            |list: Option<ast::ParamList>| list.is_some_and(|it| it.params().any(|it| of(it.ty())));
        let mut kinds = Vec::new();
        if let Some(it) = ast::MethodDecl::cast(node.clone()) {
            if params(it.param_list()) {
                kinds.push("EXPOSED_PARAMETER_TYPE");
            }
            if of(it.return_type()) {
                kinds.push("EXPOSED_FUNCTION_RETURN_TYPE");
            }
        } else if let Some(it) = ast::ConstructorDecl::cast(node.clone()) {
            if params(it.param_list()) {
                kinds.push("EXPOSED_PARAMETER_TYPE");
            }
        } else if let Some(it) = ast::FieldDecl::cast(node.clone()) {
            if of(it.ty()) {
                kinds.push("EXPOSED_PROPERTY_TYPE");
            }
        } else if let Some(it) = ast::TypeDecl::cast(node.clone()) {
            let is_interface = matches!(it, ast::TypeDecl::InterfaceDecl(_));
            let extended = it.extends_clause().into_iter().flat_map(|it| it.types());
            if extended.into_iter().any(|it| of(Some(it))) {
                kinds.push(if is_interface {
                    "EXPOSED_SUPER_INTERFACE"
                } else {
                    "EXPOSED_SUPER_CLASS"
                });
            }
            let implemented = it.implements_clause().into_iter().flat_map(|it| it.types());
            if implemented.into_iter().any(|it| of(Some(it))) {
                kinds.push("EXPOSED_SUPER_INTERFACE");
            }
            let bounds = it.type_param_list().into_iter();
            let bounds = bounds.flat_map(|it| it.type_params()).collect::<Vec<_>>();
            if bounds.iter().any(|it| it.bounds().any(|it| of(Some(it)))) {
                kinds.push("EXPOSED_TYPE_PARAMETER_BOUND");
            }
        }
        if kinds.is_empty() {
            return None;
        }
        let kinds: Vec<String> = kinds.iter().map(|it| format!("\"{it}\"")).collect();
        Some(format!("@Suppress({})", kinds.join(", ")))
    }

    /// Whether code of the file makes an object of a class outside of it, or extends it there.
    fn is_made_outside(&self, class: &SyntaxNode, or_extended: bool) -> bool {
        let Some(name) = class.children().find_map(ast::Name::cast) else {
            return false;
        };
        let own = self.facts.sema.classify_name(self.file, &name);
        let Some(Definition::Class(own)) = own else {
            return false;
        };
        let root = class.ancestors().last();
        root.into_iter()
            .flat_map(|it| it.descendants())
            .filter(|it| !class.text_range().contains_range(it.text_range()))
            .any(|it| match it.kind() {
                SyntaxKind::NEW_EXPR | SyntaxKind::METHOD_REF => {
                    let ty = it.children().find_map(ast::Type::cast);
                    ty.is_some_and(|it| {
                        self.facts.sema.resolve_type(self.file, &it).as_class() == Some(own)
                    })
                }
                SyntaxKind::EXTENDS_CLAUSE if or_extended => ast::ExtendsClause::cast(it)
                    .into_iter()
                    .flat_map(|it| it.types().collect::<Vec<_>>())
                    .any(|it| self.facts.sema.resolve_type(self.file, &it).as_class() == Some(own)),
                _ => false,
            })
    }

    /// Whether something that others see mentions a private class.
    fn is_exposed(&self, class: &SyntaxNode, _uses: &[SyntaxNode]) -> bool {
        let Some(name) = class.children().find_map(ast::Name::cast) else {
            return false;
        };
        let own = self.facts.sema.classify_name(self.file, &name);
        let Some(Definition::Class(own)) = own else {
            return false;
        };
        let Some(outer) = class.parent() else {
            return false;
        };
        outer.descendants().filter_map(ast::Type::cast).any(|ty| {
            if self.facts.sema.resolve_type(self.file, &ty).as_class() != Some(own) {
                return false;
            }
            // In a signature, not in a body.
            let mut holder = ty.syntax().parent();
            while let Some(it) = holder {
                match it.kind() {
                    SyntaxKind::BLOCK
                    | SyntaxKind::VARIABLE_DECLARATOR
                    | SyntaxKind::ARG_LIST
                    | SyntaxKind::INITIALIZER_BLOCK => return false,
                    SyntaxKind::FIELD_DECL
                    | SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::CLASS_DECL
                    | SyntaxKind::INTERFACE_DECL
                    | SyntaxKind::RECORD_DECL
                    | SyntaxKind::ENUM_DECL => {
                        let is_hidden = it
                            .ancestors()
                            .take_while(|it| *it != outer)
                            .any(|it| has(&it, SyntaxKind::PRIVATE_KW));
                        return !is_hidden && it != *class;
                    }
                    _ => holder = it.parent(),
                }
            }
            false
        })
    }

    // Classes.

    fn type_parameters(&mut self, list: Option<ast::TypeParamList>) -> (String, String) {
        let mut texts = Vec::new();
        let mut more = Vec::new();
        let is_marked = list
            .as_ref()
            .and_then(|it| it.syntax().ancestors().find_map(ast::TypeDecl::cast))
            .and_then(|it| self.class_id(&it))
            .is_some_and(|it| ide_diagnostics::is_null_marked(self.db, it));
        for param in list.into_iter().flat_map(|it| it.type_params()) {
            let Some(name) = param.name() else { continue };
            let name = library::escaped(&name.text());
            let bounds: Vec<String> = param
                .bounds()
                .flat_map(|it| match it {
                    ast::Type::IntersectionType(it) => it.types().collect::<Vec<_>>(),
                    other => vec![other],
                })
                .map(|it| self.plain_type(&it))
                .collect();
            match bounds.as_slice() {
                [] if is_marked => texts.push(format!("{name} : Any")),
                [] => texts.push(name),
                [bound] if bound == "Any" => texts.push(name),
                [bound] => texts.push(format!("{name} : {bound}")),
                many => {
                    more.extend(many.iter().map(|it| format!("{name} : {it}")));
                    texts.push(name);
                }
            }
        }
        let list = if texts.is_empty() {
            String::new()
        } else {
            format!("<{}>", texts.join(", "))
        };
        let more = if more.is_empty() {
            String::new()
        } else {
            format!(" where {}", more.join(", "))
        };
        (list, more)
    }

    fn class_id(&self, declaration: &ast::TypeDecl) -> Option<ClassId> {
        self.facts
            .sema
            .class_of_decl(self.file, declaration)
            .or_else(|| self.facts.sema.local_class_of_decl(self.file, declaration))
    }

    fn members(body: &Option<ast::ClassBody>) -> Vec<ast::Member> {
        body.iter().flat_map(|it| it.members()).collect()
    }

    fn describe(&mut self, declaration: &ast::TypeDecl, id: Option<ClassId>) -> Class {
        let node = declaration.syntax();
        let members = Self::members(&declaration.body());
        let is_local = node.parent().is_some_and(|it| {
            it.kind() != SyntaxKind::CLASS_BODY && it.kind() != SyntaxKind::COMPILATION_UNIT
        });
        let within = match declaration {
            ast::TypeDecl::InterfaceDecl(_) => Within::Interface,
            ast::TypeDecl::EnumDecl(_) => Within::Enum,
            _ if is_local => Within::Object,
            _ => Within::Class,
        };
        let outer_is_interface = node
            .ancestors()
            .skip(1)
            .find_map(ast::TypeDecl::cast)
            .is_some_and(|it| matches!(it, ast::TypeDecl::InterfaceDecl(_)));
        let is_nested = node
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::CLASS_BODY);
        let is_inner = is_nested
            && matches!(declaration, ast::TypeDecl::ClassDecl(_))
            && !has(node, SyntaxKind::STATIC_KW)
            && !outer_is_interface;
        let constructors: Vec<ast::ConstructorDecl> = members
            .iter()
            .filter_map(|it| match it {
                ast::Member::ConstructorDecl(it) => Some(it.clone()),
                _ => None,
            })
            .collect();
        let is_extended = id.is_some_and(|it| !hir::source_subclasses(self.db, it).is_empty());
        let mut class = Class {
            within,
            is_inner,
            is_object: false,
            is_final: !is_extended && !has(node, SyntaxKind::ABSTRACT_KW),
            primary: None,
            merged: Vec::new(),
            accessors: Vec::new(),
        };
        if within == Within::Class && self.is_all_static(declaration, &members, &constructors) {
            class.is_object = !is_extended && !is_inner;
        }
        if within != Within::Interface {
            if let Some(id) = id {
                self.rename_hidden_fields(&members, id);
            }
            class.accessors = self.find_accessors(&members, id);
            for (place, accessors) in &class.accessors {
                self.renamed.insert(*place, accessors.property.clone());
                for method in [Some(&accessors.getter), accessors.setter.as_ref()] {
                    if let Some(name) = method.and_then(|it| it.name()) {
                        self.accessors
                            .insert(name.syntax().text_range(), accessors.property.clone());
                    }
                }
            }
            let mut own: Vec<&ast::ConstructorDecl> = constructors
                .iter()
                .filter(|it| delegates_to_this(it).is_none())
                .collect();
            if let (Some(only), true) = (own.pop(), own.is_empty()) {
                if self.can_be_primary(only, &members) {
                    class.merged = self.merged_fields(only, &members);
                    class.primary = Some(only.clone());
                }
            }
        }
        class
    }

    /// Whether all of a class is static and nobody makes an object of it.
    fn is_all_static(
        &self,
        declaration: &ast::TypeDecl,
        members: &[ast::Member],
        constructors: &[ast::ConstructorDecl],
    ) -> bool {
        let node = declaration.syntax();
        if declaration.extends_clause().is_some()
            || declaration.implements_clause().is_some()
            || declaration.type_param_list().is_some()
            || has(node, SyntaxKind::ABSTRACT_KW)
            || constructors.len() != 1
        {
            return false;
        }
        let is_hidden = constructors.iter().all(|it| {
            has(it.syntax(), SyntaxKind::PRIVATE_KW)
                && it
                    .param_list()
                    .is_none_or(|it| it.params().next().is_none())
                && it.body().is_none_or(|it| {
                    it.statements().all(|it| {
                        matches!(it, ast::Stmt::ThrowStmt(_))
                            || it.syntax().text().to_string().starts_with("super()")
                    })
                })
        });
        let all_static = members.iter().all(|it| match it {
            ast::Member::ConstructorDecl(_) => true,
            ast::Member::InitializerBlock(it) => it.is_static(),
            ast::Member::InterfaceDecl(_)
            | ast::Member::EnumDecl(_)
            | ast::Member::RecordDecl(_)
            | ast::Member::AnnotationTypeDecl(_) => true,
            other => has(other.syntax(), SyntaxKind::STATIC_KW),
        });
        let is_made = node.ancestors().last().is_some_and(|root| {
            root.descendants().filter_map(ast::NewExpr::cast).any(|it| {
                let ty = it
                    .ty()
                    .map(|it| self.facts.sema.resolve_type(self.file, &it));
                ty.and_then(|it| it.as_class()) == self.class_id(declaration)
            })
        });
        is_hidden && all_static && !is_made
    }

    /// A field with the name of a property that the class gets from Kotlin.
    fn rename_hidden_fields(&mut self, members: &[ast::Member], class: ClassId) {
        let above = hir::all_supers(self.db, class);
        let taken: Vec<&str> = above
            .iter()
            .flat_map(|it| library::properties(&self.binary_name(*it)))
            .copied()
            .collect();
        for member in members {
            let ast::Member::FieldDecl(field) = member else {
                continue;
            };
            if has(field.syntax(), SyntaxKind::STATIC_KW) {
                continue;
            }
            for name in field.declarators().filter_map(|it| it.name()) {
                let text = name.text().to_string();
                if !taken.contains(&text.as_str()) {
                    continue;
                }
                if !has(field.syntax(), SyntaxKind::PRIVATE_KW) {
                    let what = format!(
                        "a class of this kind has the property `{text}` in Kotlin; give the field another name first"
                    );
                    self.fail(name.syntax(), &what);
                    return;
                }
                let own = format!("own{}{}", text[..1].to_uppercase(), &text[1..]);
                self.renamed.insert(name.syntax().text_range(), own);
            }
        }
    }

    fn find_accessors(
        &self,
        members: &[ast::Member],
        id: Option<ClassId>,
    ) -> Vec<(Place, Accessors)> {
        let methods: Vec<&ast::MethodDecl> = members
            .iter()
            .filter_map(|it| match it {
                ast::Member::MethodDecl(it) => Some(it),
                _ => None,
            })
            .collect();
        let mut found = Vec::new();
        for member in members {
            let ast::Member::FieldDecl(field) = member else {
                continue;
            };
            let is_private = has(field.syntax(), SyntaxKind::PRIVATE_KW);
            let is_static = has(field.syntax(), SyntaxKind::STATIC_KW);
            if !is_private || is_static || field.declarators().count() != 1 {
                continue;
            }
            let Some(name) = field.declarators().next().and_then(|it| it.name()) else {
                continue;
            };
            let place = name.syntax().text_range();
            let text = name.text().to_string();
            let mut letters = text.chars();
            let Some(first) = letters.next().filter(|it| it.is_lowercase()) else {
                continue;
            };
            let capital: String = first.to_uppercase().chain(letters).collect();
            let is_boolean =
                self.facts.declared_type(place) == Some(Ty::Primitive(PrimitiveType::Boolean));
            let property = if is_boolean && text.starts_with("is") {
                continue;
            } else if is_boolean {
                format!("is{capital}")
            } else {
                text.clone()
            };
            let getter_name = if is_boolean {
                property.clone()
            } else {
                format!("get{capital}")
            };
            let getter = methods.iter().find(|it| {
                it.name()
                    .is_some_and(|it| it.text() == getter_name.as_str())
                    && self.returns_field(it, place)
                    && self.can_become_part_of_a_property(it, id)
            });
            let Some(getter) = getter.filter(|_| !self.renamed.contains_key(&place)) else {
                continue;
            };
            // Other methods with the name of the getter would clash with it.
            let same_type = |method: &ast::MethodDecl| {
                method
                    .return_type()
                    .map(|it| self.facts.sema.resolve_type(self.file, &it))
                    == self.facts.declared_type(place)
            };
            if !same_type(getter)
                || property != text
                    && members.iter().any(|it| {
                        it.syntax()
                            .descendants()
                            .filter_map(ast::Name::cast)
                            .any(|it| {
                                it.text() == property.as_str()
                                    && it
                                        .syntax()
                                        .parent()
                                        .is_some_and(|it| it.kind() != SyntaxKind::METHOD_DECL)
                            })
                    })
            {
                continue;
            }
            let setter = methods.iter().find(|it| {
                it.name()
                    .is_some_and(|it| it.text() == format!("set{capital}").as_str())
                    && self.sets_field(it, place)
                    && self.can_become_part_of_a_property(it, id)
            });
            // A `val` can't have a setter that is somewhere else.
            let accessors = Accessors {
                property: library::escaped(&property),
                getter: (*getter).clone(),
                setter: setter.map(|it| (*it).clone()),
            };
            found.push((place, accessors));
        }
        found
    }

    fn can_become_part_of_a_property(&self, method: &ast::MethodDecl, id: Option<ClassId>) -> bool {
        let node = method.syntax();
        let is_plain = !has(node, SyntaxKind::STATIC_KW)
            && !has(node, SyntaxKind::SYNCHRONIZED_KW)
            && !has(node, SyntaxKind::PRIVATE_KW)
            && method.throws_clause().is_none()
            && method.type_param_list().is_none();
        let has_annotations =
            modifiers_of(node).is_some_and(|it| it.annotations().next().is_some());
        let comments = node
            .descendants_with_tokens()
            .filter(|it| {
                matches!(
                    it.kind(),
                    SyntaxKind::LINE_COMMENT | SyntaxKind::BLOCK_COMMENT
                )
            })
            .count();
        let Some(own) = id.and_then(|_| self.facts.sema.method_of_decl(self.file, node)) else {
            return false;
        };
        is_plain
            && !has_annotations
            && comments == 0
            && !self.facts.is_overridden(own)
            && overridden_methods(self.db, own).methods.is_empty()
    }

    fn returns_field(&self, method: &ast::MethodDecl, field: Place) -> bool {
        let statements: Vec<ast::Stmt> = method
            .body()
            .into_iter()
            .flat_map(|it| it.statements())
            .collect();
        let takes_none = method
            .param_list()
            .is_none_or(|it| it.params().next().is_none());
        match statements.as_slice() {
            [ast::Stmt::ReturnStmt(it)] => {
                takes_none && it.expr().and_then(|it| self.facts.place_of(&it)) == Some(field)
            }
            _ => false,
        }
    }

    fn sets_field(&self, method: &ast::MethodDecl, field: Place) -> bool {
        let statements: Vec<ast::Stmt> = method
            .body()
            .into_iter()
            .flat_map(|it| it.statements())
            .collect();
        let params: Vec<ast::Param> = method
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .collect();
        let ([ast::Stmt::ExprStmt(statement)], [param]) =
            (statements.as_slice(), params.as_slice())
        else {
            return false;
        };
        let Some(ast::Expr::AssignExpr(assignment)) = statement.expr() else {
            return false;
        };
        let place = param.name().map(|it| it.syntax().text_range());
        let same_type = param
            .ty()
            .map(|it| self.facts.sema.resolve_type(self.file, &it))
            == self.facts.declared_type(field);
        method.return_type().is_some_and(|it| it.is_void())
            && same_type
            && assignment
                .op_token()
                .is_some_and(|it| it.kind() == SyntaxKind::EQ)
            && assignment.lhs().and_then(|it| self.facts.place_of(&it)) == Some(field)
            && assignment.rhs().and_then(|it| self.facts.place_of(&it)) == place
    }

    /// Whether the code of a constructor can stand in an `init` block.
    fn can_be_primary(&self, constructor: &ast::ConstructorDecl, members: &[ast::Member]) -> bool {
        let returns = constructor.syntax().descendants().any(|it| {
            it.kind() == SyntaxKind::RETURN_STMT
                && !it.ancestors().skip(1).any(|it| {
                    matches!(it.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_DECL)
                })
        });
        // In Kotlin the initializers of the fields see the parameters.
        let params: Vec<String> = constructor
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .filter_map(|it| it.name())
            .map(|it| it.text().to_string())
            .collect();
        let hides = members.iter().any(|it| {
            let (ast::Member::FieldDecl(_) | ast::Member::InitializerBlock(_)) = it else {
                return false;
            };
            !has(it.syntax(), SyntaxKind::STATIC_KW)
                && it
                    .syntax()
                    .descendants()
                    .filter_map(ast::NameRef::cast)
                    .any(|it| params.iter().any(|param| it.text() == param.as_str()))
        });
        // The code before `super(…)` of new versions of Java.
        let early = constructor.body().is_some_and(|it| {
            explicit_call(constructor).is_some_and(|call| {
                it.statements().next().is_some_and(|first| {
                    !first
                        .syntax()
                        .text_range()
                        .contains_range(call.syntax().text_range())
                })
            })
        });
        !returns && !hides && !early && constructor.type_param_list().is_none()
    }

    /// The fields that a constructor only copies its parameters to.
    fn merged_fields(
        &self,
        constructor: &ast::ConstructorDecl,
        members: &[ast::Member],
    ) -> Vec<(Place, ast::VariableDeclarator)> {
        let mut merged = Vec::new();
        let params: Vec<ast::Param> = constructor
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .collect();
        for statement in constructor
            .body()
            .into_iter()
            .flat_map(|it| it.statements())
        {
            if statement
                .syntax()
                .descendants()
                .any(|it| it.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
            {
                continue;
            }
            let pair = (|| {
                let ast::Stmt::ExprStmt(it) = &statement else {
                    return None;
                };
                let ast::Expr::AssignExpr(it) = it.expr()? else {
                    return None;
                };
                if it.op_token()?.kind() != SyntaxKind::EQ {
                    return None;
                }
                let field = self.facts.place_of(&it.lhs()?)?;
                let param = self.facts.place_of(&it.rhs()?)?;
                let own_param = params.iter().find(|it| {
                    it.name()
                        .is_some_and(|it| it.syntax().text_range() == param)
                })?;
                let declarator = members.iter().find_map(|it| match it {
                    ast::Member::FieldDecl(it) if it.declarators().count() == 1 => {
                        let own = it.declarators().next()?;
                        (own.name()?.syntax().text_range() == field).then_some(own)
                    }
                    _ => None,
                })?;
                let has_comment = declarator
                    .syntax()
                    .parent()?
                    .children_with_tokens()
                    .any(|it| it.kind().is_comment());
                let same_name = own_param.name()?.text() == declarator.name()?.text();
                let same_type = self.facts.declared_type(field) == self.facts.declared_type(param);
                let same_null = self.facts.is_nullable(field) == self.facts.is_nullable(param)
                    && self.facts.has_null_elements(field) == self.facts.has_null_elements(param);
                let trailing = statement
                    .syntax()
                    .next_sibling_or_token()
                    .is_some_and(|it| it.kind().is_comment());
                let ok = same_name
                    && same_type
                    && same_null
                    && !has_comment
                    && !self
                        .renamed
                        .get(&field)
                        .is_some_and(|it| it.starts_with("own"))
                    && !trailing
                    && declarator.initializer().is_none()
                    && !own_param.is_varargs()
                    && !self.facts.is_written(param);
                ok.then_some((param, declarator))
            })();
            match pair {
                Some(pair) => merged.push(pair),
                None => break,
            }
        }
        merged
    }

    fn class(&mut self, declaration: &ast::TypeDecl) {
        let node = declaration.syntax().clone();
        let id = self.class_id(declaration);
        let class = self.describe(declaration, id);
        self.documentation(declaration.doc_comment());
        for annotation in self.annotations(&node, "") {
            self.line(&annotation);
        }
        let Some(name) = declaration.name() else {
            return;
        };
        let mut head = if class.within == Within::Object {
            String::new()
        } else {
            self.visibility(&node, Some(&name)).to_owned()
        };
        if let Some(suppress) = self.may_expose(&node, &head) {
            self.line(&suppress);
        }
        if class.is_inner {
            head.push_str("inner ");
        }
        let is_sealed = has(&node, SyntaxKind::SEALED_KW);
        if is_sealed {
            head.push_str("sealed ");
        }
        let is_function = matches!(declaration, ast::TypeDecl::InterfaceDecl(_))
            && !is_sealed
            && id.is_some_and(|it| self.is_functional(it));
        match declaration {
            ast::TypeDecl::InterfaceDecl(_) if is_function => head.push_str("fun interface "),
            ast::TypeDecl::InterfaceDecl(_) => head.push_str("interface "),
            ast::TypeDecl::EnumDecl(_) => head.push_str("enum class "),
            _ if class.is_object => head.push_str("object "),
            _ => {
                if has(&node, SyntaxKind::ABSTRACT_KW) && !is_sealed {
                    head.push_str("abstract ");
                } else if !class.is_final && !is_sealed {
                    head.push_str("open ");
                }
                head.push_str("class ");
            }
        }
        head.push_str(&library::escaped(&name.text()));
        let (params, more) = self.type_parameters(declaration.type_param_list());
        head.push_str(&params);
        if let Some(primary) = &class.primary {
            if !class.is_object {
                let own = self.primary_head(primary, &class);
                let has_others = Self::members(&declaration.body()).iter().any(|it| {
                    matches!(it, ast::Member::ConstructorDecl(it) if it.syntax() != primary.syntax())
                });
                if own.is_empty() && has_others {
                    head.push_str("()");
                }
                head.push_str(&own);
            }
        }
        let supers = self.supertypes(declaration, &class);
        if !supers.is_empty() {
            head.push_str(&format!(" : {}", supers.join(", ")));
        }
        head.push_str(&more);
        let body = self.class_body(declaration.body(), &class);
        if body == "{}" {
            self.line(&head);
        } else {
            self.line(&format!("{head} {body}"));
        }
    }

    fn is_functional(&self, class: ClassId) -> bool {
        let ty = hir::this_ty(self.db, class);
        let Some(found) = hir::functional_method(self.db, self.facts.platform, &ty) else {
            return false;
        };
        // Kotlin counts `toString()` as well.
        let has_more = hir::class_data(self.db, class).is_none_or(|it| {
            let is_open = |it: &hir::MethodData| {
                !it.flags.is_static()
                    && !it.flags.contains(Modifiers::DEFAULT)
                    && !it.flags.contains(Modifiers::PRIVATE)
            };
            it.methods.iter().filter(|it| is_open(it)).count() > 1
        });
        !has_more && hir::method_data(self.db, found.id).is_some_and(|it| it.type_params.is_empty())
    }

    fn supertypes(&mut self, declaration: &ast::TypeDecl, class: &Class) -> Vec<String> {
        let mut supers = Vec::new();
        let shape = Shape {
            read_only: true,
            of_super: true,
            ..Shape::default()
        };
        let extended: Vec<ast::Type> = declaration
            .extends_clause()
            .into_iter()
            .flat_map(|it| it.types())
            .collect();
        let implemented: Vec<ast::Type> = declaration
            .implements_clause()
            .into_iter()
            .flat_map(|it| it.types())
            .collect();
        if matches!(declaration, ast::TypeDecl::InterfaceDecl(_)) {
            supers.extend(
                extended
                    .iter()
                    .map(|it| self.super_type(it, shape, declaration)),
            );
            return supers;
        }
        let has_constructors = Self::members(&declaration.body())
            .iter()
            .any(|it| matches!(it, ast::Member::ConstructorDecl(_)));
        for ty in &extended {
            let text = self.super_type(ty, shape, declaration);
            let args = match &class.primary {
                Some(primary) => match explicit_call(primary) {
                    Some(call) => {
                        let target = self.facts.called(call.syntax());
                        self.targets.push(Target::Nowhere);
                        let args = call.arg_list().map(|it| self.arguments(&it, target));
                        self.targets.pop();
                        args.unwrap_or_else(|| "()".to_owned())
                    }
                    None => "()".to_owned(),
                },
                None if has_constructors => String::new(),
                None => "()".to_owned(),
            };
            supers.push(format!("{text}{args}"));
        }
        supers.extend(
            implemented
                .iter()
                .map(|it| self.super_type(it, shape, declaration)),
        );
        supers
    }

    /// `Iterator` as the supertype of a class that can't remove anything.
    fn super_type(&mut self, ty: &ast::Type, shape: Shape, declaration: &ast::TypeDecl) -> String {
        let resolved = self.facts.sema.resolve_type(self.file, ty);
        if let Ty::Class(class, args) = &resolved {
            if args.is_empty() && self.has_bound_of_itself(*class) {
                let what =
                    "a raw type is extended whose type arguments can't be written; name them first";
                self.fail(ty.syntax(), what);
            }
        }
        let changes = Self::members(&declaration.body())
            .iter()
            .any(|it| match it {
                ast::Member::MethodDecl(it) => it.name().is_some_and(|it| {
                    matches!(
                        it.text().as_str(),
                        "remove" | "add" | "put" | "set" | "setValue" | "clear"
                    )
                }),
                _ => false,
            });
        let is_iterable = self.is_class(&resolved, "java/lang/Iterable");
        let shape = Shape {
            read_only: !changes && !is_iterable
                || !changes && self.is_class(&resolved, "java/util/Iterator"),
            ..shape
        };
        self.kotlin_type(&resolved, shape, Some(ty))
    }

    /// `SELF extends A<SELF>`.
    fn has_bound_of_itself(&self, class: hir::ClassId) -> bool {
        let count = hir::class_data(self.db, class).map_or(0, |it| it.type_params.len());
        (0..count).any(|idx| {
            let param = hir::TypeParamId {
                owner: hir::GenericOwner::Class(class),
                idx: idx as u32,
            };
            let bounds = hir::type_param_bounds(self.db, param);
            bounds
                .iter()
                .any(|it| matches!(it, Ty::Class(_, args) if !args.is_empty()))
        })
    }

    /// The parameters of the class.
    fn primary_head(&mut self, constructor: &ast::ConstructorDecl, class: &Class) -> String {
        let visibility = if class.within == Within::Enum {
            ""
        } else {
            self.visibility(constructor.syntax(), None)
        };
        let mut annotations = self.annotations(constructor.syntax(), "");
        annotations.extend(self.throws(constructor.throws_clause()));
        annotations.extend(self.may_expose(constructor.syntax(), visibility));
        let mut params = Vec::new();
        for param in constructor
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
        {
            let place = param.name().map(|it| it.syntax().text_range());
            let merged = class.merged.iter().find(|(it, _)| Some(*it) == place);
            match merged {
                Some((_, declarator)) => {
                    if let Some(field) = declarator.syntax().parent().and_then(ast::FieldDecl::cast)
                    {
                        params.push(self.property(&field, declarator, class, true));
                    }
                }
                None => params.push(self.parameter(&param)),
            }
        }
        let is_plain = visibility.is_empty() && annotations.is_empty();
        if is_plain && params.is_empty() {
            return String::new();
        }
        let word = if is_plain {
            String::new()
        } else {
            let annotations = if annotations.is_empty() {
                String::new()
            } else {
                annotations.join(" ") + " "
            };
            format!(" {annotations}{visibility}constructor")
        };
        let is_long = params.iter().map(String::len).sum::<usize>() > 80;
        let params = if is_long {
            let gap = self.broken();
            let list: Vec<String> = params.iter().map(|it| format!("{gap}{it}")).collect();
            format!("({}\n{})", list.join(","), "    ".repeat(self.indent))
        } else {
            format!("({})", params.join(", "))
        };
        format!("{word}{params}")
    }

    fn parameter(&mut self, param: &ast::Param) -> String {
        let (Some(name), Some(ty)) = (param.name(), param.ty()) else {
            return String::new();
        };
        let place = name.syntax().text_range();
        let annotations = self.annotations(param.syntax(), "");
        let annotations = if annotations.is_empty() {
            String::new()
        } else {
            annotations.join(" ") + " "
        };
        let own = library::escaped(&name.text());
        if param.is_varargs() {
            let shape = Shape {
                nullable: self.facts.has_null_elements(place),
                ..Shape::default()
            };
            let ty = self.type_with(&ty, shape, 0);
            return format!("{annotations}vararg {own}: {ty}");
        }
        let resolved = self.facts.sema.resolve_type(self.file, &ty);
        let is_array = matches!(&resolved, Ty::Array(it) if !matches!(**it, Ty::Primitive(_)))
            || param.extra_dims() > 0;
        let shape = Shape {
            nullable: self.facts.is_nullable(place),
            null_elements: self.facts.has_null_elements(place),
            only_read: is_array && self.is_only_read(place),
            ..Shape::default()
        };
        let ty = self.type_with(&ty, shape, param.extra_dims());
        format!("{annotations}{own}: {ty}")
    }

    /// Whether an array only has its elements and its size read.
    pub(super) fn is_only_read(&self, array: Place) -> bool {
        let uses = self.facts.uses.get(&array).map_or(&[][..], Vec::as_slice);
        uses.iter().all(|it| {
            let Some(name) = it.parent() else {
                return false;
            };
            let Some(user) = name.parent() else {
                return false;
            };
            match user.kind() {
                SyntaxKind::ARRAY_ACCESS => {
                    let is_array = user.first_child().as_ref() == Some(&name);
                    let is_written = user
                        .parent()
                        .and_then(ast::AssignExpr::cast)
                        .is_some_and(|it| it.lhs().is_some_and(|it| *it.syntax() == user));
                    is_array && !is_written
                }
                SyntaxKind::FIELD_ACCESS | SyntaxKind::BINARY_EXPR => true,
                SyntaxKind::FOREACH_STMT => true,
                _ => false,
            }
        })
    }

    fn throws(&mut self, clause: Option<ast::ThrowsClause>) -> Option<String> {
        let types: Vec<String> = clause?
            .types()
            .map(|it| self.facts.sema.resolve_type(self.file, &it))
            .filter(|it| !matches!(it, Ty::TypeParam(_)))
            .map(|it| format!("{}::class", self.kotlin_type(&it, Shape::default(), None)))
            .collect();
        (!types.is_empty()).then(|| format!("@Throws({})", types.join(", ")))
    }

    /// The members of an anonymous class.
    pub(super) fn object_body(&mut self, body: &ast::ClassBody) -> String {
        let members: Vec<ast::Member> = body.members().collect();
        let class = Class {
            within: Within::Object,
            is_inner: false,
            is_object: false,
            is_final: true,
            primary: None,
            merged: Vec::new(),
            accessors: Vec::new(),
        };
        _ = members;
        let jumps = std::mem::take(&mut self.jumps);
        let text = self.class_body(Some(body.clone()), &class);
        self.jumps = jumps;
        text
    }

    fn class_body(&mut self, body: Option<ast::ClassBody>, class: &Class) -> String {
        let Some(body) = body else {
            return "{}".to_owned();
        };
        let targets = std::mem::take(&mut self.targets);
        let before = std::mem::take(&mut self.before);
        let elements: Vec<SyntaxElement> = body.syntax().children_with_tokens().collect();
        let is_static = |element: &SyntaxElement| self.goes_to_companion(element, class);
        let statics: Vec<bool> = elements.iter().map(is_static).collect();
        // The code of the constructor runs after all initializers of fields.
        let last_field = elements.iter().rposition(|it| {
            matches!(
                it.kind(),
                SyntaxKind::FIELD_DECL | SyntaxKind::INITIALIZER_BLOCK
            ) && it.as_node().is_some_and(|it| {
                !has(it, SyntaxKind::STATIC_KW)
                    && !ast::InitializerBlock::cast(it.clone()).is_some_and(|it| it.is_static())
            })
        });
        // A comment behind it on its line still belongs to it.
        let last_field = last_field.map(|field| {
            let after = elements[field + 1..].iter().take_while(|it| {
                it.kind().is_comment()
                    || it.as_token().is_some_and(|it| {
                        it.kind() == SyntaxKind::WHITESPACE && !it.text().contains('\n')
                    })
            });
            let after = after.collect::<Vec<_>>();
            let comments = after.iter().rposition(|it| it.kind().is_comment());
            field + comments.map_or(0, |it| it + 1)
        });
        let text = self.braces(|this| {
            this.scopes.push(Default::default());
            this.enum_constants(&body, class);
            this.write_members(&elements, &statics, false, class, last_field);
            this.scopes.pop();
            if statics.iter().any(|it| *it) {
                let inside = this.braces(|this| {
                    this.scopes.push(Default::default());
                    this.write_members(&elements, &statics, true, class, None);
                    this.scopes.pop();
                });
                if inside != "{}" {
                    if !this.out.is_empty() && !this.out.ends_with("\n\n") {
                        this.line("");
                    }
                    this.line(&format!("companion object {inside}"));
                }
            }
        });
        self.targets = targets;
        self.before = before;
        text
    }

    fn goes_to_companion(&self, element: &SyntaxElement, class: &Class) -> bool {
        if class.is_object || class.within == Within::Object || class.is_inner {
            return false;
        }
        let Some(node) = element.as_node() else {
            return false;
        };
        match node.kind() {
            SyntaxKind::FIELD_DECL => {
                class.within == Within::Interface || has(node, SyntaxKind::STATIC_KW)
            }
            SyntaxKind::METHOD_DECL => has(node, SyntaxKind::STATIC_KW),
            SyntaxKind::INITIALIZER_BLOCK => {
                ast::InitializerBlock::cast(node.clone()).is_some_and(|it| it.is_static())
            }
            _ => false,
        }
    }

    fn write_members(
        &mut self,
        elements: &[SyntaxElement],
        statics: &[bool],
        of_companion: bool,
        class: &Class,
        last_field: Option<usize>,
    ) {
        if !of_companion && last_field.is_none() {
            self.constructor_code(class);
        }
        for (idx, element) in elements.iter().enumerate() {
            // A comment belongs to the member that follows.
            let member = elements[idx..]
                .iter()
                .position(|it| it.as_node().is_some())
                .map(|it| idx + it);
            let is_trailing = element.kind().is_comment()
                && element.prev_sibling_or_token().is_some_and(|it| {
                    it.as_node().is_some()
                        || it.kind() == SyntaxKind::WHITESPACE
                            && it.as_token().is_some_and(|it| !it.text().contains('\n'))
                            && it
                                .prev_sibling_or_token()
                                .is_some_and(|it| it.as_node().is_some())
                });
            let owner = if is_trailing {
                (0..idx).rev().find(|it| elements[*it].as_node().is_some())
            } else {
                member
            };
            let is_static = owner.is_some_and(|it| statics[it]);
            if is_static != of_companion {
                continue;
            }
            let has_empty_line = self.is_after_empty_line(element)
                || element.as_node().is_some_and(|it| {
                    it.kind() == SyntaxKind::METHOD_DECL && !self.out.ends_with("*/\n")
                });
            if has_empty_line && !self.out.is_empty() && !self.out.ends_with("\n\n") {
                self.line("");
            }
            match element {
                NodeOrToken::Token(token) if token.kind().is_comment() => {
                    if !self.comments.contains(&token.text_range()) {
                        self.own_comment(token);
                    }
                    if Some(idx) == last_field && !of_companion {
                        self.constructor_code(class);
                    }
                }
                NodeOrToken::Token(_) => {}
                NodeOrToken::Node(node) => {
                    if let Some(member) = ast::Member::cast(node.clone()) {
                        self.member(&member, class, of_companion);
                        for comment in self.left_comments(node) {
                            self.line(&comment);
                        }
                    }
                    if Some(idx) == last_field && !of_companion {
                        self.constructor_code(class);
                    }
                }
            }
        }
        while self.out.ends_with("\n\n") {
            self.out.pop();
        }
    }

    /// The code of the constructor that became a part of the class.
    fn constructor_code(&mut self, class: &Class) {
        let Some(primary) = class.primary.clone().filter(|_| !class.is_object) else {
            return;
        };
        let Some(body) = primary.body() else { return };
        let inner = self.braces(|this| {
            this.scopes.push(Default::default());
            for param in primary.param_list().into_iter().flat_map(|it| it.params()) {
                let Some(name) = param.name() else { continue };
                if this.facts.is_written(name.syntax().text_range()) {
                    let name = library::escaped(&name.text());
                    this.line(&format!("var {name} = {name}"));
                }
            }
            this.constructor_statements(&body, class);
            this.scopes.pop();
        });
        if inner != "{}" {
            if !self.out.is_empty() && !self.out.ends_with("\n\n") {
                self.line("");
            }
            self.line(&format!("init {inner}"));
        }
    }

    fn constructor_statements(&mut self, body: &ast::Block, class: &Class) {
        self.targets.push(Target::Function {
            result: Ty::Void,
            nullable: false,
        });
        let merged: Vec<Place> = class.merged.iter().map(|(it, _)| *it).collect();
        let mut left = merged.len();
        for element in body.syntax().children_with_tokens() {
            if self.is_after_empty_line(&element)
                && !self.out.is_empty()
                && !self.out.ends_with("\n\n")
            {
                self.line("");
            }
            match element {
                NodeOrToken::Token(it) if it.kind().is_comment() => self.own_comment(&it),
                NodeOrToken::Token(_) => {}
                NodeOrToken::Node(it) => {
                    if it.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                        || it
                            .children()
                            .any(|it| it.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
                    {
                        continue;
                    }
                    let Some(statement) = ast::Stmt::cast(it) else {
                        continue;
                    };
                    if left > 0 {
                        left -= 1;
                        continue;
                    }
                    self.statement(&statement);
                }
            }
        }
        while self.out.ends_with("\n\n") {
            self.out.pop();
        }
        self.targets.pop();
    }

    fn enum_constants(&mut self, body: &ast::ClassBody, class: &Class) {
        if class.within != Within::Enum {
            return;
        }
        let constants: Vec<ast::EnumConstant> = body.enum_constants().collect();
        let has_members = body
            .syntax()
            .children()
            .any(|it| ast::Member::cast(it).is_some());
        for (idx, constant) in constants.iter().enumerate() {
            let mut before = Vec::new();
            let mut element = constant.syntax().prev_sibling_or_token();
            while let Some(it) = element {
                match &it {
                    NodeOrToken::Token(token) if token.kind().is_comment() => {
                        if !self.comments.contains(&token.text_range()) {
                            before.push(token.clone());
                        }
                    }
                    NodeOrToken::Token(token)
                        if token.kind() == SyntaxKind::WHITESPACE
                            || token.kind() == SyntaxKind::COMMA => {}
                    _ => break,
                }
                element = it.prev_sibling_or_token();
            }
            for token in before.iter().rev() {
                self.own_comment(token);
            }
            self.comments_before(constant.syntax());
            self.documentation(constant.doc_comment());
            let annotations: Vec<ast::Annotation> = constant.annotations().collect();
            for annotation in &annotations {
                if let Some(text) = self.annotation(annotation, "", None) {
                    self.line(&text);
                }
            }
            let name = constant
                .name()
                .map(|it| library::escaped(&it.text()))
                .unwrap_or_default();
            let target = self.facts.called(constant.syntax());
            self.before.push(Vec::new());
            let args = constant.arg_list().map(|it| self.arguments(&it, target));
            self.before.pop();
            let args = args.filter(|it| it != "()").unwrap_or_default();
            let inner = match constant.body() {
                Some(it) => format!(" {}", self.object_body(&it)),
                None => String::new(),
            };
            let end = if idx + 1 < constants.len() {
                ","
            } else if has_members {
                ";"
            } else {
                ""
            };
            self.line(&format!("{name}{args}{inner}{end}"));
        }
        if constants.is_empty() && has_members {
            self.line(";");
        }
        if has_members {
            self.line("");
        }
    }

    // Members.

    fn member(&mut self, member: &ast::Member, class: &Class, of_companion: bool) {
        if ast::TypeDecl::cast(member.syntax().clone()).is_none() {
            self.comments_before(member.syntax());
        }
        self.before.push(Vec::new());
        match member {
            ast::Member::FieldDecl(it) => self.field(it, class, of_companion),
            ast::Member::MethodDecl(it) => self.method(it, class, of_companion),
            ast::Member::ConstructorDecl(it) => self.constructor(it, class),
            ast::Member::InitializerBlock(it) => {
                self.targets.push(Target::Nowhere);
                let body = self.block(it.body());
                self.targets.pop();
                self.line(&format!("init {body}"));
            }
            other => {
                if let Some(declaration) = ast::TypeDecl::cast(other.syntax().clone()) {
                    self.type_declaration(&declaration);
                }
            }
        }
        if self.before.pop().is_some_and(|it| !it.is_empty()) {
            self.fail(member.syntax(), "a value needs a name in front of a member");
        }
    }

    fn field(&mut self, field: &ast::FieldDecl, class: &Class, _of_companion: bool) {
        let is_merged = field.declarators().any(|declarator| {
            class
                .merged
                .iter()
                .any(|(_, it)| it.syntax() == declarator.syntax())
        });
        if is_merged {
            return;
        }
        self.documentation(field.doc_comment());
        for declarator in field.declarators() {
            let text = self.property(field, &declarator, class, false);
            self.line(&text);
        }
    }

    /// A field as a property; in the head of the class it has no value.
    fn property(
        &mut self,
        field: &ast::FieldDecl,
        declarator: &ast::VariableDeclarator,
        class: &Class,
        in_head: bool,
    ) -> String {
        let (Some(name), Some(ty)) = (declarator.name(), field.ty()) else {
            return String::new();
        };
        let node = field.syntax();
        let place = name.syntax().text_range();
        let in_interface = class.within == Within::Interface;
        let is_static = in_interface || has(node, SyntaxKind::STATIC_KW);
        let is_final = in_interface || has(node, SyntaxKind::FINAL_KW);
        let mut declared = self.facts.sema.resolve_type(self.file, &ty);
        for _ in 0..declarator.extra_dims() {
            declared = Ty::array(declared);
        }
        let nullable = self.facts.is_nullable(place);
        let accessors = class
            .accessors
            .iter()
            .find(|(it, _)| *it == place)
            .map(|(_, it)| (it.property.clone(), it.getter.clone(), it.setter.clone()));
        let is_written = self.facts.is_written(place);
        let set_at_start = self.facts.is_set_at_the_start(place);
        let written_later = self.facts.is_written_later(place);
        let is_value = is_final || !is_written && declarator.initializer().is_some();
        // A field that others can see they can also change.
        let is_private = has(node, SyntaxKind::PRIVATE_KW);
        let is_value = is_final
            || is_value && is_private
            || is_private && set_at_start && !written_later && !is_static && self.set_once(place);

        let mut text = String::new();
        let annotations = self.annotations(node, "field");
        for annotation in annotations {
            text.push_str(&annotation);
            if in_head {
                text.push(' ');
            } else {
                text.push_str(&format!("\n{}", "    ".repeat(self.indent)));
            }
        }
        for (word, annotation) in [
            (SyntaxKind::VOLATILE_KW, "@Volatile "),
            (SyntaxKind::TRANSIENT_KW, "@Transient "),
        ] {
            if has(node, word) {
                text.push_str(annotation);
            }
        }
        let visibility = match &accessors {
            Some((_, getter, _)) => self.visibility(getter.syntax(), getter.name().as_ref()),
            None if in_interface => "",
            None => self.visibility(node, Some(&name)),
        };
        let getter = accessors.as_ref().map(|(_, getter, _)| getter.clone());
        let suppress = match &getter {
            Some(getter) => self.may_expose(getter.syntax(), visibility),
            None => self.may_expose(node, visibility),
        };
        if let Some(suppress) = suppress {
            text.push_str(&suppress.replace("FUNCTION_RETURN", "PROPERTY"));
            text.push(' ');
        }
        if let Some(getter) = getter.filter(|_| visibility == "internal ") {
            let id = self.method_id(&getter);
            let kept = getter
                .name()
                .and_then(|it| self.kept_name(visibility, id, &it.text()));
            if let Some(kept) = kept {
                text.push_str(&format!("{} ", kept.replacen('@', "@get:", 1)));
            }
        }
        let constant = self.const_value(declarator, &declared, is_static && is_final, class);
        let is_const = constant.is_some();
        // Annotations promise that it has a value once somebody asks.
        let is_late = declarator.initializer().is_none()
            && !set_at_start
            && !is_value
            && !nullable
            && self.facts.is_never_null(place)
            && matches!(declared, Ty::Class(..) | Ty::Array(_));
        if visibility != "private "
            && !is_late
            && accessors.is_none()
            && !is_const
            && class.within != Within::Object
        {
            text.push_str("@JvmField ");
        }
        text.push_str(visibility);
        if is_const {
            text.push_str("const ");
        }
        if is_late {
            text.push_str("lateinit ");
        }
        text.push_str(if is_value { "val " } else { "var " });
        let own = match (&accessors, self.renamed.get(&place)) {
            (Some((property, ..)), _) => property.clone(),
            (None, Some(other)) => other.clone(),
            (None, None) => library::escaped(&name.text()),
        };
        text.push_str(&own);
        let full_type = self.type_for(&ty, place, declarator.extra_dims());
        if in_head {
            return format!("{text}: {full_type}");
        }
        self.targets.push(Target::Nowhere);
        let value = match constant {
            Some(value) => Some(value),
            None => declarator.initializer().map(|it| {
                self.given(&it, &Taker::new(declared.clone(), nullable))
                    .text
            }),
        };
        self.targets.pop();
        let is_said = declarator.initializer().is_some_and(|it| {
            (is_private || is_const)
                && !nullable
                && self.says_its_type(&it, &declared)
                && !matches!(bare(&it), ast::Expr::MethodCall(_))
        });
        if !is_said {
            text.push_str(&format!(": {full_type}"));
        }
        match value {
            Some(value) => text.push_str(&format!(" = {value}")),
            None if is_late || set_at_start && (!is_static || is_final) => {}
            None => {
                let default = match &declared {
                    Ty::Primitive(it) => zero(*it),
                    _ => "null",
                };
                text.push_str(&format!(" = {default}"));
            }
        }
        if let Some((_, _, setter)) = &accessors {
            let is_hidden = match setter {
                Some(it) => {
                    let of_setter = self.visibility(it.syntax(), it.name().as_ref());
                    (of_setter != visibility).then(|| of_setter.trim().to_owned())
                }
                None if is_value => None,
                None => Some("private".to_owned()),
            };
            if let Some(hidden) = is_hidden.filter(|it| !it.is_empty()) {
                text.push_str(&format!("\n{}{hidden} set", "    ".repeat(self.indent + 1)));
            }
            if is_value && setter.is_some() {
                text = text.replacen("val ", "var ", 1);
            }
        }
        text
    }

    fn set_once(&self, place: Place) -> bool {
        self.facts.writes.get(&place).is_some_and(|writes| {
            let mut constructors: Vec<SyntaxNode> = writes
                .iter()
                .filter_map(|it| {
                    it.ancestors()
                        .find(|it| it.kind() == SyntaxKind::CONSTRUCTOR_DECL)
                })
                .collect();
            let count = constructors.len();
            constructors.dedup();
            count == writes.len()
                && constructors.len() == count
                && writes.iter().all(|it| {
                    it.kind() == SyntaxKind::ASSIGN_EXPR
                        && it
                            .parent()
                            .and_then(|it| it.parent())
                            .and_then(|it| it.parent())
                            .is_some_and(|it| it.kind() == SyntaxKind::CONSTRUCTOR_DECL)
                })
        })
    }

    /// The value of a `const val`.
    fn const_value(
        &mut self,
        declarator: &ast::VariableDeclarator,
        declared: &Ty,
        is_constant: bool,
        class: &Class,
    ) -> Option<String> {
        if !is_constant || class.within == Within::Object || class.is_inner {
            return None;
        }
        let is_simple =
            matches!(declared, Ty::Primitive(_)) || self.is_class(declared, "java/lang/String");
        let value = declarator.initializer().filter(|_| is_simple)?;
        let node = declarator.syntax().parent()?;
        _ = node;
        let id = match self
            .facts
            .sema
            .classify_name(self.file, &declarator.name()?)?
        {
            Definition::Field(id) => id,
            _ => return None,
        };
        let constant = hir::field_constant(self.db, id)?;
        let text = self
            .given(&value, &Taker::new(declared.clone(), false))
            .text;
        let has_condition = value.syntax().descendants_with_tokens().any(|it| {
            matches!(
                it.kind(),
                SyntaxKind::CONDITIONAL_EXPR | SyntaxKind::TEXT_BLOCK
            )
        });
        if !has_condition {
            return Some(text);
        }
        Some(match constant {
            hir::Constant::Str(it) => super::expressions::quoted(&it, '"'),
            other => other.render(),
        })
    }

    fn constructor(&mut self, constructor: &ast::ConstructorDecl, class: &Class) {
        let is_primary = class
            .primary
            .as_ref()
            .is_some_and(|it| it.syntax() == constructor.syntax());
        if class.is_object {
            // Its comments say why nobody makes one.
            for token in constructor.syntax().descendants_with_tokens() {
                if token.kind().is_comment() {
                    self.comments.insert(token.text_range());
                }
            }
            return;
        }
        if is_primary {
            if let Some(doc) = constructor.doc_comment() {
                self.comments.insert(doc.text_range());
            }
            return;
        }
        self.documentation(constructor.doc_comment());
        for annotation in self.annotations(constructor.syntax(), "") {
            self.line(&annotation);
        }
        if let Some(throws) = self.throws(constructor.throws_clause()) {
            self.line(&throws);
        }
        let visibility = if class.within == Within::Enum {
            ""
        } else {
            self.visibility(constructor.syntax(), None)
        };
        if let Some(suppress) = self.may_expose(constructor.syntax(), visibility) {
            self.line(&suppress);
        }
        let params: Vec<String> = constructor
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .map(|it| self.parameter(&it))
            .collect();
        let call = explicit_call(constructor);
        self.targets.push(Target::Nowhere);
        let delegate = match &call {
            Some(call) => {
                let target = self.facts.called(call.syntax());
                let word = if call.is_super() { "super" } else { "this" };
                let args = call.arg_list().map(|it| self.arguments(&it, target));
                format!(" : {word}{}", args.unwrap_or_else(|| "()".to_owned()))
            }
            None => {
                let extends = constructor
                    .syntax()
                    .ancestors()
                    .find_map(ast::TypeDecl::cast)
                    .is_some_and(|it| it.extends_clause().is_some());
                if extends {
                    " : super()".to_owned()
                } else {
                    String::new()
                }
            }
        };
        self.targets.pop();
        let body = self.braces(|this| {
            this.scopes.push(Default::default());
            for param in constructor
                .param_list()
                .into_iter()
                .flat_map(|it| it.params())
            {
                let Some(name) = param.name() else { continue };
                if this.facts.is_written(name.syntax().text_range()) {
                    let name = library::escaped(&name.text());
                    this.line(&format!("var {name} = {name}"));
                }
            }
            if let Some(body) = constructor.body() {
                let nothing = Class {
                    within: class.within,
                    is_inner: class.is_inner,
                    is_object: false,
                    is_final: true,
                    primary: None,
                    merged: Vec::new(),
                    accessors: Vec::new(),
                };
                this.constructor_statements(&body, &nothing);
            }
            this.scopes.pop();
        });
        let body = if body == "{}" && !delegate.is_empty() {
            String::new()
        } else {
            format!(" {body}")
        };
        self.line(&format!(
            "{visibility}constructor({}){delegate}{body}",
            params.join(", ")
        ));
    }

    fn method(&mut self, method: &ast::MethodDecl, class: &Class, of_companion: bool) {
        let node = method.syntax();
        let is_accessor = class.accessors.iter().any(|(_, it)| {
            it.getter.syntax() == node || it.setter.as_ref().is_some_and(|it| it.syntax() == node)
        });
        if is_accessor {
            if let Some(doc) = method.doc_comment() {
                self.comments.insert(doc.text_range());
            }
            return;
        }
        let (Some(name), Some(result)) = (method.name(), method.return_type()) else {
            return;
        };
        let place = name.syntax().text_range();
        let id = match self.facts.sema.classify_name(self.file, &name) {
            Some(Definition::Method(id)) => Some(id),
            _ => None,
        };
        self.documentation(method.doc_comment());
        for annotation in self.annotations(node, "") {
            self.line(&annotation);
        }
        if let Some(throws) = self.throws(method.throws_clause()) {
            self.line(&throws);
        }
        if has(node, SyntaxKind::SYNCHRONIZED_KW) {
            self.line("@Synchronized");
        }
        let is_static = has(node, SyntaxKind::STATIC_KW);
        let visibility = self.visibility(node, Some(&name));
        if is_static
            && !visibility.starts_with("private")
            && class.within != Within::Object
            && !class.is_inner
        {
            self.line("@JvmStatic");
        }
        let annotations = [
            self.kept_name(visibility, id, &name.text()),
            self.may_expose(node, visibility),
        ];
        for annotation in annotations.into_iter().flatten() {
            self.line(&annotation);
        }
        self.is_kept_for_java(node, id);
        _ = of_companion;
        let overridden: Vec<MethodId> = match id {
            Some(id) if !is_static && !has(node, SyntaxKind::PRIVATE_KW) => {
                let found = overridden_methods(self.db, id);
                if found.undecided {
                    self.fail(node, "what this overrides isn't known");
                }
                found.methods.iter().map(|it| it.method).collect()
            }
            _ => Vec::new(),
        };
        let text = name.text().to_string();
        let params: Vec<ast::Param> = method
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .collect();
        // `clone` and `finalize` aren't there in Kotlin.
        let is_override = overridden.iter().any(|it| {
            let owner = self.binary_name(it.class);
            owner != "java/lang/Object"
                || matches!(text.as_str(), "equals" | "hashCode" | "toString")
                || text == "clone" && self.is_cloneable(id)
        });
        let was_protected = overridden.iter().any(|it| {
            hir::method_flags(self.db, *it).is_some_and(|it| it.contains(Modifiers::PROTECTED))
        });
        let mut head = visibility.to_owned();
        if is_override && was_protected && visibility.is_empty() && has(node, SyntaxKind::PUBLIC_KW)
        {
            head.push_str("public ");
        }
        let is_abstract = has(node, SyntaxKind::ABSTRACT_KW);
        let has_body = method.body().is_some();
        if is_abstract && class.within != Within::Interface {
            head.push_str("abstract ");
        }
        if has(node, SyntaxKind::NATIVE_KW) {
            head.push_str("external ");
        }
        if is_override {
            if has(node, SyntaxKind::FINAL_KW) && !class.is_final {
                head.push_str("final ");
            }
            head.push_str("override ");
        } else if !is_abstract
            && class.within != Within::Interface
            && id.is_some_and(|it| self.facts.is_overridden(it))
        {
            head.push_str("open ");
        }
        let (types, more) = self.type_parameters(method.type_param_list());
        let types = if types.is_empty() {
            types
        } else {
            format!("{types} ")
        };
        let resolved = {
            let mut ty = self.facts.sema.resolve_type(self.file, &result);
            for _ in 0..method.extra_dims() {
                ty = Ty::array(ty);
            }
            ty
        };
        let nullable = self.facts.is_nullable(place);
        let result_text = self.type_for(&result, place, method.extra_dims());
        // Methods that are properties in Kotlin, or have another name there.
        let takes_int = params.first().is_some_and(|it| {
            it.ty()
                .is_some_and(|it| self.facts.sema.resolve_type(self.file, &it) == Ty::INT)
        });
        let known = overridden.iter().find_map(|it| {
            library::member(&self.binary_name(it.class), &text, params.len(), takes_int)
        });
        let body = method.body().map(|body| {
            self.targets.push(Target::Function {
                result: resolved.clone(),
                nullable,
            });
            let text = self.braces(|this| {
                this.scopes.push(Default::default());
                for param in &params {
                    let Some(name) = param.name() else { continue };
                    if this.facts.is_written(name.syntax().text_range()) {
                        let name = library::escaped(&name.text());
                        this.line(&format!("var {name} = {name}"));
                    }
                }
                this.block_inside(&body);
                this.scopes.pop();
            });
            self.targets.pop();
            text
        });
        let body = body.map(|it| format!(" {it}")).unwrap_or_default();
        if let Some(Member::Property(property)) = known {
            let ty = if matches!(property, "message" | "cause")
                && !result_text.ends_with('?')
                && class.within == Within::Object
            {
                format!("{result_text}?")
            } else {
                result_text
            };
            if !has_body {
                self.line(&format!("{head}val {property}: {ty}"));
                return;
            }
            self.line(&format!("{head}val {property}: {ty}"));
            self.indent += 1;
            let body = body.trim_start().replace('\n', "\n    ");
            self.line(&format!("get() {body}"));
            self.indent -= 1;
            return;
        }
        let own_name = match known {
            Some(Member::Function(it)) => it.to_owned(),
            Some(Member::Index) => "get".to_owned(),
            _ => library::escaped(&text),
        };
        let element = self.element_taken(id, &overridden, &text);
        let of_super = id.map(|it| self.types_of_overridden(it, &overridden));
        let of_super = of_super.unwrap_or_default();
        let params: Vec<String> = params
            .iter()
            .enumerate()
            .map(|(idx, it)| {
                let ty = element.as_ref().or_else(|| of_super.get(idx)?.as_ref());
                match (ty, it.name()) {
                    (Some(ty), Some(name)) => {
                        format!("{}: {ty}", library::escaped(&name.text()))
                    }
                    _ => self.parameter(it),
                }
            })
            .collect();
        let is_long = params.iter().map(String::len).sum::<usize>() > 90;
        let params = if is_long {
            let gap = self.broken();
            let list: Vec<String> = params.iter().map(|it| format!("{gap}{it}")).collect();
            format!("{}\n{}", list.join(","), "    ".repeat(self.indent))
        } else {
            params.join(", ")
        };
        let result = if resolved == Ty::Void {
            String::new()
        } else {
            format!(": {result_text}")
        };
        self.line(&format!(
            "{head}fun {types}{own_name}({params}){result}{more}{body}"
        ));
    }

    /// `matches(Object it)` can override `matches(T it)` in Java. Kotlin wants the same types.
    fn types_of_overridden(
        &self,
        method: MethodId,
        overridden: &[MethodId],
    ) -> Vec<Option<String>> {
        let own = hir::method_sig(self.db, method);
        let platform = self.facts.platform;
        let this = hir::this_ty(self.db, method.class);
        for other in overridden {
            let sig = hir::method_sig(self.db, *other);
            let Some(Ty::Class(_, args)) = hir::find_super(self.db, platform, &this, other.class)
            else {
                continue;
            };
            if args.is_empty() || sig.params.len() != own.params.len() {
                continue;
            }
            let subst = hir::Subst::for_class(self.db, platform, other.class, &args);
            let types = own.params.iter().zip(&sig.params).map(|(own, other)| {
                let wanted = other.subst(&subst);
                let is_erased =
                    self.is_class(own, "java/lang/Object") && matches!(wanted, Ty::TypeParam(_));
                is_erased.then(|| self.kotlin_type(&wanted, Shape::default(), None))
            });
            return types.collect();
        }
        Vec::new()
    }

    /// `remove(Object)` of a collection takes an element in Kotlin, and `removeAll` a collection
    /// of them.
    fn element_taken(
        &self,
        method: Option<MethodId>,
        overridden: &[MethodId],
        name: &str,
    ) -> Option<String> {
        let class = method?.class;
        let of = |binary: &str| {
            overridden
                .iter()
                .any(|it| self.binary_name(it.class) == binary)
        };
        let own = hir::method_sig(self.db, method?);
        if own.params.len() != 1 || own.params[0] == Ty::INT {
            return None;
        }
        let (owner, idx) = match name {
            "remove" | "contains" | "removeAll" | "retainAll" | "containsAll"
                if of("java/util/Collection") =>
            {
                ("java/util/Collection", 0)
            }
            "indexOf" | "lastIndexOf" if of("java/util/List") => ("java/util/List", 0),
            "get" | "remove" | "containsKey" if of("java/util/Map") => ("java/util/Map", 0),
            "containsValue" if of("java/util/Map") => ("java/util/Map", 1),
            _ => return None,
        };
        let platform = self.facts.platform;
        let owner = hir::lookup_class(self.db, platform, owner)?;
        let found = hir::find_super(self.db, platform, &hir::this_ty(self.db, class), owner)?;
        let Ty::Class(_, args) = found else {
            return None;
        };
        let element = self.kotlin_type(args.get(idx)?, Shape::default(), None);
        Some(if name.ends_with("All") {
            format!("Collection<{element}>")
        } else {
            element
        })
    }

    fn method_id(&self, method: &ast::MethodDecl) -> Option<MethodId> {
        match self.facts.sema.classify_name(self.file, &method.name()?)? {
            Definition::Method(id) => Some(id),
            _ => None,
        }
    }

    /// Two things that Java allows and that break the Java code around the class.
    fn is_kept_for_java(&mut self, node: &SyntaxNode, method: Option<MethodId>) {
        let Some(method) = method else { return };
        let is_static = has(node, SyntaxKind::STATIC_KW);
        if is_static && !has(node, SyntaxKind::PRIVATE_KW) {
            let Some(data) = hir::method_data(self.db, method) else {
                return;
            };
            let own = hir::method_sig(self.db, method);
            let is_same = |class: ClassId| {
                hir::methods_named(self.db, class, data.name.as_str())
                    .into_iter()
                    .map(|idx| MethodId { class, idx })
                    .any(|it| {
                        let flags = hir::method_flags(self.db, it);
                        let sig = hir::method_sig(self.db, it);
                        flags.is_some_and(|it| it.is_static() && !it.contains(Modifiers::PRIVATE))
                            && sig.params == own.params
                    })
            };
            let above = hir::all_supers(self.db, method.class);
            let hidden = above.iter().copied().find(|it| {
                hir::class_data(self.db, *it).is_some_and(|it| !it.is_interface()) && is_same(*it)
            });
            if let Some(class) = hidden {
                let name = self.class_name(class, None);
                let what = format!(
                    "the static method `{}` hides the one of `{name}`; give it another name first",
                    data.name
                );
                self.fail(node, &what);
            }
            let below = hir::source_subclasses(self.db, method.class);
            if let Some(class) = below.into_iter().find(|it| is_same(*it)) {
                let name = self.class_name(class, None);
                let what = format!(
                    "`{name}` hides the static method `{}`; give it another name first",
                    data.name
                );
                self.fail(node, &what);
            }
            return;
        }
        if !self.is_for_the_package(node) || !self.facts.is_overridden(method) {
            return;
        }
        let below = hir::source_subclasses(self.db, method.class);
        let hidden = below.into_iter().find(|class| {
            hir::class_source_file(self.db, *class) != Some(self.file)
                && hir::method_data(self.db, method).is_some_and(|data| {
                    hir::methods_named(self.db, *class, data.name.as_str())
                        .into_iter()
                        .map(|idx| MethodId { class: *class, idx })
                        .any(|it| {
                            let flags = hir::method_flags(self.db, it);
                            flags.is_some_and(|it| it.visibility() == hir::Visibility::Package)
                                && overridden_methods(self.db, it)
                                    .methods
                                    .iter()
                                    .any(|it| it.method == method)
                        })
                })
        });
        if let Some(class) = hidden {
            let name = self.class_name(class, None);
            let what = format!(
                "`{name}` overrides this for its package only, which Kotlin can't say; make both `protected` or `public` first"
            );
            self.fail(node, &what);
        }
    }

    fn is_cloneable(&self, method: Option<MethodId>) -> bool {
        let cloneable = hir::lookup_class(self.db, self.facts.platform, "java/lang/Cloneable");
        matches!((method, cloneable), (Some(method), Some(cloneable))
            if hir::is_subclass_of(self.db, method.class, cloneable))
    }

    // Records and annotations.

    fn record(&mut self, declaration: &ast::TypeDecl) {
        let node = declaration.syntax().clone();
        let id = self.class_id(declaration);
        self.documentation(declaration.doc_comment());
        for annotation in self.annotations(&node, "") {
            self.line(&annotation);
        }
        let Some(name) = declaration.name() else {
            return;
        };
        let components: Vec<ast::Param> = declaration
            .record_components()
            .into_iter()
            .flat_map(|it| it.params())
            .collect();
        let body = declaration.body();
        let members = Self::members(&body);
        let mut class = Class {
            within: Within::Class,
            is_inner: false,
            is_object: false,
            is_final: true,
            primary: None,
            merged: Vec::new(),
            accessors: Vec::new(),
        };
        let names: Vec<String> = components
            .iter()
            .filter_map(|it| it.name())
            .map(|it| it.text().to_string())
            .collect();
        for member in &members {
            match member {
                ast::Member::ConstructorDecl(it) => {
                    let is_compact = it.param_list().is_none();
                    let is_canonical = !is_compact && delegates_to_this(it).is_none();
                    if is_canonical {
                        self.fail(
                            it.syntax(),
                            "a record with a constructor of its own has no counterpart in Kotlin",
                        );
                    }
                    if is_compact {
                        let writes = it
                            .syntax()
                            .descendants()
                            .filter_map(ast::AssignExpr::cast)
                            .any(|it| {
                                it.lhs().is_some_and(|it| {
                                    names.iter().any(|name| it.syntax().text() == name.as_str())
                                })
                            });
                        if writes {
                            self.fail(
                                it.syntax(),
                                "the constructor of a record changes its parameters",
                            );
                        }
                        class.primary = Some(it.clone());
                    }
                }
                ast::Member::MethodDecl(it) => {
                    let takes_none = it
                        .param_list()
                        .is_none_or(|it| it.params().next().is_none());
                    let is_component = it
                        .name()
                        .is_some_and(|it| names.iter().any(|name| it.text() == name.as_str()));
                    if takes_none && is_component {
                        self.fail(
                            it.syntax(),
                            "a record with an accessor of its own has no counterpart in Kotlin",
                        );
                    }
                }
                _ => {}
            }
        }
        let mut params = Vec::new();
        for component in &components {
            let text = self.parameter(component);
            match text.strip_prefix("vararg ") {
                Some(rest) => params.push(format!("vararg val {rest}")),
                None => {
                    let (annotations, rest) = match text.rfind(") ") {
                        Some(at) if text.starts_with('@') => text.split_at(at + 2),
                        _ => ("", text.as_str()),
                    };
                    params.push(format!("{annotations}val {rest}"));
                }
            }
        }
        let visibility = if node
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::BLOCK)
        {
            ""
        } else {
            self.visibility(&node, Some(&name))
        };
        let (types, more) = self.type_parameters(declaration.type_param_list());
        let supers = self.supertypes(declaration, &class);
        let supers = if supers.is_empty() {
            String::new()
        } else {
            format!(" : {}", supers.join(", "))
        };
        // `record.name()` is `record.name` from now on.
        if let Some(id) = id {
            for name in components.iter().filter_map(|it| it.name()) {
                let methods = hir::methods_named(self.db, id, &name.text());
                for idx in methods {
                    let method = MethodId { class: id, idx };
                    if let Some(source) = Definition::Method(method).source(self.db) {
                        self.accessors
                            .insert(source.focus_range, library::escaped(&name.text()));
                    }
                }
            }
        }
        let is_empty = components.is_empty();
        self.line("@JvmRecord");
        let kind = if is_empty { "class" } else { "data class" };
        let body = self.class_body(body, &class);
        let body = if body == "{}" {
            String::new()
        } else {
            format!(" {body}")
        };
        self.line(&format!(
            "{visibility}{kind} {}{types}({}){supers}{more}{body}",
            library::escaped(&name.text()),
            params.join(", ")
        ));
    }

    fn annotation_class(&mut self, declaration: &ast::TypeDecl) {
        let node = declaration.syntax().clone();
        self.documentation(declaration.doc_comment());
        for annotation in self.annotations(&node, "") {
            self.line(&annotation);
        }
        let Some(name) = declaration.name() else {
            return;
        };
        let mut params = Vec::new();
        self.indent += 1;
        for member in Self::members(&declaration.body()) {
            let ast::Member::MethodDecl(element) = &member else {
                self.fail(
                    member.syntax(),
                    "an annotation of Kotlin has only parameters",
                );
                continue;
            };
            let (Some(name), Some(ty)) = (element.name(), element.return_type()) else {
                continue;
            };
            let resolved = self.facts.sema.resolve_type(self.file, &ty);
            let of_class =
                matches!(&resolved, Ty::Class(..) if self.is_class(&resolved, "java/lang/Class"));
            let text = self.plain_type(&ty).replace("Class<", "KClass<");
            if text.contains("KClass<") && !of_class && !matches!(resolved, Ty::Array(_)) {
                self.fail(ty.syntax(), "this type of an element isn't known");
            }
            let text = text.replace("KClass<", "kotlin.reflect.KClass<");
            let mut line = String::new();
            if let Some(doc) = element.doc_comment() {
                line.push_str(&self.comment(&doc));
                line.push_str(&format!("\n{}", "    ".repeat(self.indent)));
            }
            line.push_str(&format!("val {}: {text}", library::escaped(&name.text())));
            let default = element.default_value();
            if let Some(default) = default {
                let inner = default.syntax().children().find_map(ast::Annotation::cast);
                let value = match (default.expr(), inner) {
                    (Some(ast::Expr::ArrayInitializer(it)), _) => {
                        let mut values = Vec::new();
                        for value in it.exprs() {
                            values.push(self.annotation_value(&value));
                        }
                        format!("[{}]", values.join(", "))
                    }
                    (Some(value), _) => {
                        let value = self.annotation_value(&value);
                        if matches!(resolved, Ty::Array(_)) {
                            format!("[{value}]")
                        } else {
                            value
                        }
                    }
                    (None, Some(it)) => {
                        let text = self.annotation(&it, "", None).unwrap_or_default();
                        text.trim_start_matches('@').to_owned()
                    }
                    _ => String::new(),
                };
                line.push_str(&format!(" = {value}"));
            }
            params.push(line);
        }
        self.indent -= 1;
        let visibility = self.visibility(&node, Some(&name));
        let name = library::escaped(&name.text());
        if params.is_empty() {
            self.line(&format!("{visibility}annotation class {name}"));
            return;
        }
        let gap = self.broken();
        let params: Vec<String> = params.iter().map(|it| format!("{gap}{it}")).collect();
        let end = format!("\n{}", "    ".repeat(self.indent));
        self.line(&format!(
            "{visibility}annotation class {name}({}{end})",
            params.join(",")
        ));
    }

    fn annotation_value(&mut self, value: &ast::Expr) -> String {
        self.expr(value).text.replace("::class.java", "::class")
    }
}
