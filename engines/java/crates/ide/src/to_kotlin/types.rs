//! semadex: types as Kotlin writes them.

use hir::{ClassId, Definition, PrimitiveType, Ty, Wildcard};
use syntax::{
    ast::{self, AstNode},
    SyntaxNode,
};

use super::{facts::Place, library, Converter};

pub(super) fn primitive(ty: PrimitiveType) -> &'static str {
    match ty {
        PrimitiveType::Boolean => "Boolean",
        PrimitiveType::Byte => "Byte",
        PrimitiveType::Short => "Short",
        PrimitiveType::Int => "Int",
        PrimitiveType::Long => "Long",
        PrimitiveType::Char => "Char",
        PrimitiveType::Float => "Float",
        PrimitiveType::Double => "Double",
    }
}

/// How the parts of a type are written.
#[derive(Clone, Copy, Default)]
pub(super) struct Shape {
    pub nullable: bool,
    /// The elements of an array can be null.
    pub null_elements: bool,
    /// Nobody writes to the array, so that one of a subtype fits as well.
    pub only_read: bool,
    /// `List` and not `MutableList`: the class that is extended.
    pub read_only: bool,
    /// The type is extended.
    pub of_super: bool,
}

impl Converter<'_> {
    /// The type of a declaration of the file.
    pub(super) fn type_for(&self, ty: &ast::Type, place: Place, dimensions: usize) -> String {
        let shape = Shape {
            nullable: self.facts.is_nullable(place),
            null_elements: self.facts.has_null_elements(place),
            only_read: self.is_local(place) && self.is_only_read(place),
            ..Shape::default()
        };
        self.type_with(ty, shape, dimensions)
    }

    fn is_local(&self, place: Place) -> bool {
        let holder = self.facts.declaration(place).and_then(|it| it.parent());
        holder.is_some_and(|it| it.kind() == syntax::SyntaxKind::LOCAL_VAR_DECL)
    }

    pub(super) fn type_with(&self, ty: &ast::Type, shape: Shape, dimensions: usize) -> String {
        let mut resolved = self.facts.sema.resolve_type(self.file, ty);
        for _ in 0..dimensions {
            resolved = Ty::array(resolved);
        }
        self.kotlin_type(&resolved, shape, Some(ty))
    }

    pub(super) fn plain_type(&self, ty: &ast::Type) -> String {
        self.type_with(ty, Shape::default(), 0)
    }

    /// A type in Kotlin; `written` is how the file writes it, for the names of classes.
    pub(super) fn kotlin_type(&self, ty: &Ty, shape: Shape, written: Option<&ast::Type>) -> String {
        let text = match ty {
            Ty::Primitive(it) => return self.of_kotlin(primitive(*it).to_owned()),
            Ty::Void => return "Unit".to_owned(),
            Ty::Null | Ty::Unknown => match written {
                Some(written) => self.unresolved(written),
                None => "Any?".to_owned(),
            },
            Ty::Array(element) => match &**element {
                Ty::Primitive(it) => format!("{}Array", primitive(*it)),
                element => {
                    let of_element = Shape {
                        nullable: shape.null_elements,
                        ..Shape::default()
                    };
                    let written = written.map(|it| match it {
                        ast::Type::ArrayType(array) => array.element().unwrap_or(it.clone()),
                        other => other.clone(),
                    });
                    let element = self.kotlin_type(element, of_element, written.as_ref());
                    let out = if shape.only_read { "out " } else { "" };
                    format!("{}<{out}{element}>", self.of_kotlin("Array".to_owned()))
                }
            },
            Ty::TypeParam(param) if self.is_of_constructor(*param) => {
                // Constructors have no type parameters in Kotlin.
                let bounds = hir::type_param_bounds(self.db, *param);
                match bounds.first() {
                    Some(bound) => return self.kotlin_type(bound, shape, None),
                    None => "Any".to_owned(),
                }
            }
            Ty::TypeParam(param) => hir::type_param_name(self.db, *param).to_string(),
            Ty::Wildcard(it) => return self.wildcard(it, written),
            Ty::Intersection(parts) => match parts.first() {
                Some(first) => self.kotlin_type(first, shape, None),
                None => "Any".to_owned(),
            },
            Ty::Class(class, args) => {
                let binary = self.binary_name(*class);
                let mapped = library::kotlin_class(&binary);
                let name = match mapped {
                    Some(name) if shape.read_only => self.of_kotlin(name.replace("Mutable", "")),
                    Some(name) => self.of_kotlin(name.to_owned()),
                    None => self.class_name(*class, written),
                };
                let own = hir::class_data(self.db, *class).map_or(0, |it| it.type_params.len());
                if own == 0 {
                    name
                } else if args.is_empty() && shape.of_super {
                    let args = (0..own).map(|idx| {
                        let param = hir::TypeParamId {
                            owner: hir::GenericOwner::Class(*class),
                            idx: idx as u32,
                        };
                        let bounds = hir::type_param_bounds(self.db, param);
                        match bounds.first() {
                            Some(it) if !self.is_class(it, "java/lang/Object") => {
                                self.kotlin_type(it, Shape::default(), None)
                            }
                            _ => "Any?".to_owned(),
                        }
                    });
                    format!("{name}<{}>", args.collect::<Vec<_>>().join(", "))
                } else if args.is_empty() {
                    let of_collection = library::is_collection(&binary);
                    let arg = if of_collection { "Any?" } else { "*" };
                    format!("{name}<{}>", vec![arg; own].join(", "))
                } else {
                    let written_args: Vec<ast::Type> = match written {
                        Some(ast::Type::ClassType(it)) => it
                            .type_arg_list()
                            .into_iter()
                            .flat_map(|it| it.args())
                            .collect(),
                        _ => Vec::new(),
                    };
                    let args: Vec<String> = args
                        .iter()
                        .take(own)
                        .enumerate()
                        .map(|(idx, arg)| {
                            let of_arg = Shape {
                                nullable: shape.null_elements && idx + 1 == own,
                                ..Shape::default()
                            };
                            self.kotlin_type(arg, of_arg, written_args.get(idx))
                        })
                        .collect();
                    format!("{name}<{}>", args.join(", "))
                }
            }
        };
        if shape.nullable && !text.ends_with('?') {
            text + "?"
        } else {
            text
        }
    }

    /// The name of a type of Kotlin where the package or an import has a class with that name.
    fn of_kotlin(&self, name: String) -> String {
        let first = name.split('.').next().unwrap_or_default();
        let scope = hir::TypeScope::file(self.file);
        let found = match hir::resolve_simple_type(self.db, &scope, first) {
            Some(hir::TypeNs::Class(it)) => self.binary_name(it),
            _ => return name,
        };
        let package = found.rsplit_once('/').map_or("", |(it, _)| it);
        if matches!(package, "java/lang" | "java/util") {
            return name;
        }
        let is_collection = ["Iterable", "Iterator", "Collection", "List", "Set", "Map"]
            .into_iter()
            .any(|it| first.ends_with(it));
        if is_collection {
            format!("kotlin.collections.{name}")
        } else {
            format!("kotlin.{name}")
        }
    }

    fn is_of_constructor(&self, param: hir::TypeParamId) -> bool {
        match param.owner {
            hir::GenericOwner::Method(method) => {
                hir::method_data(self.db, method).is_some_and(|it| it.is_constructor)
            }
            hir::GenericOwner::Class(_) => false,
        }
    }

    fn wildcard(&self, wildcard: &Wildcard, written: Option<&ast::Type>) -> String {
        let bound = match written {
            Some(ast::Type::WildcardType(it)) => it.bound(),
            _ => None,
        };
        let of = |ty: &Ty| self.kotlin_type(ty, Shape::default(), bound.as_ref());
        match wildcard {
            Wildcard::Unbounded => "*".to_owned(),
            Wildcard::Extends(ty) => format!("out {}", of(ty)),
            Wildcard::Super(ty) => format!("in {}", of(ty)),
            Wildcard::Capture {
                lower: Some(lower), ..
            } => format!("in {}", of(lower)),
            Wildcard::Capture { upper, .. } => format!("out {}", of(upper)),
        }
    }

    /// A type that the project doesn't know, as it is written.
    fn unresolved(&self, written: &ast::Type) -> String {
        let text = written.syntax().text().to_string();
        text.replace("? extends ", "out ")
            .replace("? super ", "in ")
            .replace('?', "*")
    }

    /// The name of a class as this file can write it.
    pub(super) fn class_name(&self, class: ClassId, written: Option<&ast::Type>) -> String {
        if let Some(ast::Type::ClassType(it)) = written {
            let segments = it.segments();
            let is_that = segments.last().is_some_and(|last| {
                hir::class_data(self.db, class).is_some_and(|it| it.name.as_str() == last)
            });
            if is_that && !self.is_inherited_name(class, segments.len(), it.syntax()) {
                return super::path(&segments);
            }
        }
        let Some(data) = hir::class_data(self.db, class) else {
            return self.binary_name(class).replace(['/', '$'], ".");
        };
        let simple = library::escaped(data.name.as_str());
        if self.is_in_scope(class, data.name.as_str()) {
            return simple;
        }
        match hir::outer_class(self.db, class) {
            Some(outer) if self.is_member_in_scope(class, outer, data.name.as_str()) => simple,
            Some(outer) => format!("{}.{simple}", self.class_name(outer, None)),
            None if data.package().is_empty() => simple,
            None => {
                let package: Vec<syntax::SmolStr> = data
                    .package()
                    .split('/')
                    .map(syntax::SmolStr::new)
                    .collect();
                format!("{}.{simple}", super::path(&package))
            }
        }
    }

    /// Whether the code is in the class that has `class`, and no other class hides it there.
    fn is_member_in_scope(&self, class: ClassId, outer: ClassId, name: &str) -> bool {
        self.within.contains(&outer)
            && self
                .within
                .iter()
                .rev()
                .find_map(|it| hir::nested_class(self.db, *it, name))
                .is_some_and(|it| it == class)
    }

    fn is_in_scope(&self, class: ClassId, name: &str) -> bool {
        let scope = hir::TypeScope::file(self.file);
        let found = hir::resolve_simple_type(self.db, &scope, name);
        if matches!(found, Some(hir::TypeNs::Class(it)) if it == class) {
            return true;
        }
        // Local classes have no other name.
        hir::class_header(self.db, class)
            .is_some_and(|it| it.flags.contains(hir::Modifiers::LOCAL_CLASS))
    }

    /// The class whose static member an expression in front of a dot stands for.
    pub(super) fn class_meant(&self, expr: &ast::Expr) -> Option<ClassId> {
        let name = match expr {
            ast::Expr::NameExpr(it) => it.name_ref()?,
            ast::Expr::FieldAccess(it) => it.name_ref()?,
            _ => return None,
        };
        match self.facts.meaning(&name)? {
            Definition::Class(class) => Some(*class),
            _ => None,
        }
    }

    /// The name of a class in front of one of its static members.
    pub(super) fn static_owner(&self, class: ClassId, written: Option<&SyntaxNode>) -> String {
        let binary = self.binary_name(class);
        if library::is_hidden_by_kotlin(&binary) {
            return binary.replace(['/', '$'], ".");
        }
        match written {
            Some(written)
                if !self.is_inherited_name(
                    class,
                    written.text().to_string().split('.').count(),
                    written,
                ) =>
            {
                let text: String = written
                    .text()
                    .to_string()
                    .chars()
                    .filter(|it| !it.is_whitespace())
                    .collect();
                let segments: Vec<syntax::SmolStr> =
                    text.split('.').map(syntax::SmolStr::new).collect();
                super::path(&segments)
            }
            _ => self.class_name(class, None),
        }
    }

    /// Whether a name of `count` parts starts with a class that Java finds in a supertype. Kotlin
    /// looks for it only in the classes around, and in the imports.
    fn is_inherited_name(&self, class: ClassId, count: usize, at: &SyntaxNode) -> bool {
        let mut first = class;
        for _ in 1..count {
            match hir::outer_class(self.db, first) {
                Some(it) => first = it,
                // The rest is the package.
                None => return false,
            }
        }
        let Some(outer) = hir::outer_class(self.db, first) else {
            return false;
        };
        let name = hir::class_data(self.db, first).map(|it| it.name.clone());
        if name.is_some_and(|it| self.is_in_scope(first, it.as_str())) {
            return false;
        }
        !at.ancestors()
            .filter_map(ast::TypeDecl::cast)
            .any(|it| self.facts.sema.class_of_decl(self.file, &it) == Some(outer))
    }
}
