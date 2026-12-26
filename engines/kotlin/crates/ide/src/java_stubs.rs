//! semadex: Kotlin files as Java sees them.
//!
//! A Java analyzer can't read Kotlin. The Kotlin compiler decides what a
//! Kotlin file looks like from Java (`fun top()` of `a.kt` is `AKt.top()`,
//! `val name` is `getName()`), and this module writes the same thing as Java
//! source without bodies, one file per class. It's never compiled: it's read
//! by the Java engine as one more source root, whose own problems nobody
//! asks for.
//!
//! What Java can't call by name isn't written: `private` members, `internal`
//! ones (their names are mangled), functions taking value classes (mangled as
//! well) and those with `reified` type parameters. A type that isn't known is
//! written as [`UNKNOWN_TYPE`], a class that doesn't exist, so that the Java
//! engine stays silent about what uses it.

use std::sync::Arc;

use hir::{
    Callable, CallableSignature, ClassKind, ClassType, DeprecationLevel, FunctionType, Item,
    ItemId, ItemKind, ItemLocation, ItemSourceMap, ItemTree, Modifiers, Name, Nullability,
    Signature, SourceDatabase, SourceFile, Substitution, Ty, TypeArgument, TypeRef, Types,
    Variance, Visibility, class_substitution, item_tree, overridden_directly,
};
use syntax::ast::AstNode as _;
use syntax::ast::kotlin::{ClassDeclaration, PropertyDeclaration};
use syntax::{Parse, SyntaxNode, named_children};

const SUPPRESS_WILDCARDS: &str = "JvmSuppressWildcards";

/// Stands for a type that isn't known.
const UNKNOWN_TYPE: &str = "semadex.unknown.Type";

/// How deep a type is written: a deeper one is as good as unknown.
const MAX_TYPE_DEPTH: usize = 12;

/// One Java file standing for a class of a Kotlin file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct JavaStub {
    /// `com/example/Name.java`
    pub path: String,
    pub lines: Vec<StubLine>,
    /// It holds a file's top-level functions and properties: several Kotlin
    /// files may write one (`@file:JvmMultifileClass`).
    pub facade: bool,
}

/// A line of Java, and where the Kotlin name it stands for is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StubLine {
    pub text: String,
    pub name_offset: Option<u32>,
}

/// What `file`, named `stem`.kt, looks like from Java.
#[salsa::tracked(returns(clone))]
pub(crate) fn java_stubs(
    db: &dyn SourceDatabase,
    file: SourceFile,
    stem: String,
) -> Arc<Vec<JavaStub>> {
    // Native and JavaScript code has no classes on the JVM.
    if !hir::sees_jdk_from(db, file) {
        return Arc::default();
    }
    Arc::new(Writer::new(db, file).file(&stem))
}

/// Where a type is written, which decides how its arguments are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// What a function gives, a field, a supertype: only the projections the
    /// source writes are written.
    Result,
    /// What a function takes: `List<Shape>` is `List<? extends Shape>`.
    Parameter,
}

/// An annotation as written.
struct Written<'tree> {
    /// `get` of `@get:JvmName("x")`.
    target: Option<String>,
    /// The class's last name.
    name: String,
    arguments: Vec<SyntaxNode<'tree>>,
}

struct Writer<'db> {
    db: &'db dyn SourceDatabase,
    file: SourceFile,
    tree: Arc<ItemTree>,
    map: Arc<ItemSourceMap>,
    parse: Arc<Parse>,
    types: Types<'db>,
}

/// What is known of a function beyond its signature.
struct Function<'a> {
    name: String,
    modifiers: String,
    /// The Kotlin declaration, for its type parameters.
    generics: String,
    /// The result; `None` for a constructor.
    result: Option<String>,
    parameters: Vec<Parameter>,
    throws: String,
    offset: u32,
    body: &'a str,
}

#[derive(Clone)]
struct Parameter {
    /// `int width`
    text: String,
    has_default: bool,
}

impl<'db> Writer<'db> {
    fn new(db: &'db dyn SourceDatabase, file: SourceFile) -> Writer<'db> {
        Writer {
            db,
            file,
            tree: hir::file_item_tree(db, file).clone(),
            map: hir::file_item_source_map(db, file).clone(),
            parse: hir::parse(db, file).clone(),
            types: Types::new(db, file),
        }
    }

    fn file(&self, stem: &str) -> Vec<JavaStub> {
        let mut stubs = Vec::new();
        let package = self.tree.package.to_string();
        let folder = match package.is_empty() {
            true => String::new(),
            false => format!("{}/", package.replace('.', "/")),
        };
        let mut facade: Vec<StubLine> = Vec::new();
        for id in self.tree.top_level.iter().copied() {
            let item = self.tree.item(id);
            if item.modifiers.contains(Modifiers::EXPECT) {
                continue;
            }
            match item.kind {
                ItemKind::Class(_) if is_java_name(item.name.as_str()) => {
                    let mut lines = package_line(&package);
                    self.class(id, &mut lines);
                    stubs.push(JavaStub {
                        path: format!("{folder}{}.java", item.name),
                        lines,
                        facade: false,
                    });
                }
                ItemKind::Function => self.function(id, true, &mut facade),
                ItemKind::Property { .. } => self.property(id, true, &mut facade),
                _ => {}
            }
        }
        if !facade.is_empty()
            && let Some(name) = self.facade_name(stem)
        {
            let mut lines = package_line(&package);
            lines.push(line(format!("public final class {name} {{"), None));
            lines.push(line(format!("private {name}() {{}}"), None));
            lines.append(&mut facade);
            lines.push(line("}".to_owned(), None));
            stubs.push(JavaStub {
                path: format!("{folder}{name}.java"),
                lines,
                facade: true,
            });
        }
        stubs
    }

    fn facade_name(&self, stem: &str) -> Option<String> {
        facade_name(&self.parse, stem)
    }

    fn location(&self, id: ItemId) -> ItemLocation {
        ItemLocation::in_file(self.file, id)
    }

    fn name_offset(&self, id: ItemId) -> u32 {
        self.map.ranges(id).name_range.start
    }

    /// The syntax of a declaration (of a `class_parameter`, for a property
    /// declared in the class header).
    fn node(&self, id: ItemId) -> Option<SyntaxNode<'_>> {
        let range = self.map.ranges(id).range;
        let mut node = self
            .parse
            .root()
            .descendant_for_byte_range(range.start as usize, range.end as usize)?;
        while syntax::TextRange::of(node) != range {
            node = node.parent()?;
        }
        // A node with one child spans what it does: the declaration is the
        // outermost of them.
        while let Some(parent) = node.parent()
            && syntax::TextRange::of(parent) == range
            && parent.kind() != "source_file"
        {
            node = parent;
        }
        Some(node)
    }

    /// Whether the declaration, or a class it is in, says `@JvmSuppressWildcards`.
    fn suppresses_wildcards(&self, declaration: SyntaxNode<'_>) -> bool {
        std::iter::successors(Some(declaration), |node| node.parent()).any(|node| {
            let mut annotations = self.annotations(node).into_iter();
            annotations.any(|one| one.name == SUPPRESS_WILDCARDS)
        })
    }

    fn annotations<'tree>(&self, declaration: SyntaxNode<'tree>) -> Vec<Written<'tree>> {
        let Some(modifiers) = named_children(declaration)
            .find(|child| matches!(child.kind(), "modifiers" | "parameter_modifiers"))
        else {
            return Vec::new();
        };
        named_children(modifiers)
            .filter(|child| child.kind() == "annotation")
            .filter_map(|annotation| {
                let head = self.parse.text_of(annotation);
                let head = head.split('(').next()?.trim_start_matches('@');
                let (target, class) = match head.split_once(':') {
                    Some((target, class)) => (Some(target.trim().to_owned()), class),
                    None => (None, head),
                };
                let name = class.trim().rsplit('.').next()?.to_owned();
                let arguments = named_children(annotation)
                    .find(|child| child.kind() == "constructor_invocation")
                    .and_then(|call| {
                        named_children(call).find(|child| child.kind() == "value_arguments")
                    })
                    .map(|arguments| {
                        named_children(arguments)
                            .filter(|child| child.kind() == "value_argument")
                            .collect()
                    })
                    .unwrap_or_default();
                Some(Written {
                    target,
                    name,
                    arguments,
                })
            })
            .collect()
    }

    /// `x` of `@JvmName("x")`.
    fn jvm_name(&self, annotations: &[Written<'_>], target: Option<&str>) -> Option<String> {
        let annotation = annotations
            .iter()
            .find(|one| one.name == "JvmName" && one.target.as_deref() == target)?;
        let text = self.parse.text_of(*annotation.arguments.first()?);
        Some(text.split('"').nth(1)?.to_owned())
    }

    /// `throws java.io.IOException` of `@Throws(IOException::class)`.
    fn throws(
        &self,
        annotations: &[Written<'_>],
        target: Option<&str>,
        declaration: ItemId,
    ) -> String {
        let mut classes = Vec::new();
        for annotation in annotations
            .iter()
            .filter(|one| one.name == "Throws" && one.target.as_deref() == target)
        {
            for argument in &annotation.arguments {
                let text = self.parse.text_of(*argument);
                for class in text.split(',') {
                    let class = class.trim_matches(|char: char| {
                        char.is_whitespace() || matches!(char, '[' | ']' | '*')
                    });
                    let Some(class) = class.strip_suffix("::class") else {
                        continue;
                    };
                    classes.push(self.throwable(class.trim(), declaration));
                }
            }
        }
        match classes.is_empty() {
            true => String::new(),
            false => format!(" throws {}", classes.join(", ")),
        }
    }

    fn throwable(&self, written: &str, declaration: ItemId) -> String {
        let segments = written
            .split('.')
            .map(|segment| hir_segment(segment.trim_matches('`')))
            .collect();
        let type_ref = TypeRef::Named {
            segments,
            nullable: false,
        };
        let ty = hir::written_type(self.db, self.file, self.location(declaration), &type_ref);
        self.result_type(&ty, None)
    }

    // ---- Classes ----

    fn class(&self, id: ItemId, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let ItemKind::Class(kind) = item.kind else {
            return;
        };
        let nested = item.parent.is_some();
        let mut modifiers = self.deprecated(id);
        modifiers.push_str(match (item.visibility, nested) {
            (Visibility::Private, true) => "private ",
            (Visibility::Private, false) => "",
            (Visibility::Protected, _) => "protected ",
            _ => "public ",
        });
        if nested && !item.modifiers.contains(Modifiers::INNER) {
            modifiers.push_str("static ");
        }
        let keyword = match kind {
            ClassKind::Interface => "interface",
            ClassKind::Enum => "enum",
            ClassKind::Annotation => "@interface",
            _ => "class",
        };
        let is_abstract = item.modifiers.contains(Modifiers::ABSTRACT)
            || item.modifiers.contains(Modifiers::SEALED);
        // `final` isn't written: the `all-open` plugin (Spring, JPA) opens
        // classes, and nothing in the source says so.
        match kind {
            ClassKind::Class if is_abstract => modifiers.push_str("abstract "),
            ClassKind::Object | ClassKind::CompanionObject => modifiers.push_str("final "),
            _ => {}
        }
        let generics = self.type_parameters(id);
        let supertypes = match kind {
            ClassKind::Annotation => String::new(),
            _ => self.supertypes(id, kind),
        };
        out.push(line(
            format!(
                "{modifiers}{keyword} {}{generics}{supertypes} {{",
                item.name
            ),
            Some(self.name_offset(id)),
        ));
        if kind == ClassKind::Annotation {
            self.annotation_members(id, out);
        } else {
            self.class_body(id, kind, out);
        }
        for child in item.children.iter().copied() {
            let nested = self.tree.item(child);
            if matches!(nested.kind, ItemKind::Class(_)) && is_java_name(nested.name.as_str()) {
                self.class(child, out);
            }
        }
        out.push(line("}".to_owned(), None));
    }

    fn class_body(&self, id: ItemId, kind: ClassKind, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        if kind == ClassKind::Enum {
            for child in item.children.iter().copied() {
                let entry = self.tree.item(child);
                if entry.kind == ItemKind::EnumEntry && is_java_name(entry.name.as_str()) {
                    out.push(line(
                        format!("{},", entry.name),
                        Some(self.name_offset(child)),
                    ));
                }
            }
            out.push(line(";".to_owned(), None));
            out.push(line(
                format!(
                    "public static kotlin.enums.EnumEntries<{}> getEntries() {{ throw null; }}",
                    item.name
                ),
                Some(self.name_offset(id)),
            ));
        }
        match kind {
            ClassKind::Object => {
                out.push(line(
                    format!("public static final {0} INSTANCE = null;", item.name),
                    Some(self.name_offset(id)),
                ));
                out.push(line(format!("private {}() {{}}", item.name), None));
            }
            ClassKind::CompanionObject => {
                out.push(line(format!("private {}() {{}}", item.name), None));
            }
            ClassKind::Class => self.constructors(id, out),
            _ => {}
        }
        for child in item.children.iter().copied() {
            let member = self.tree.item(child);
            match member.kind {
                ItemKind::Function => self.function(child, false, out),
                ItemKind::Property { .. } => self.property(child, false, out),
                ItemKind::Class(ClassKind::CompanionObject) => self.companion(child, out),
                _ => {}
            }
        }
        if item.modifiers.contains(Modifiers::DATA) && kind == ClassKind::Class {
            self.data_members(id, out);
        }
        if item.modifiers.contains(Modifiers::DELEGATES) {
            self.delegated_members(id, out);
        }
    }

    /// `Outer.Companion`, and what the outer class shows of it itself.
    fn companion(&self, id: ItemId, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let visibility = match item.visibility {
            Visibility::Private => "private ",
            Visibility::Protected => "protected ",
            _ => "public ",
        };
        out.push(line(
            format!("{visibility}static final {0} {0} = null;", item.name),
            Some(self.name_offset(id)),
        ));
        for child in item.children.iter().copied() {
            let Some(node) = self.node(child) else {
                continue;
            };
            let is_static = self
                .annotations(node)
                .iter()
                .any(|annotation| annotation.name == "JvmStatic");
            match self.tree.item(child).kind {
                ItemKind::Function if is_static => self.function(child, true, out),
                ItemKind::Property { .. } => {
                    self.field(child, true, out);
                    if is_static {
                        self.accessors(child, true, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn annotation_members(&self, id: ItemId, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let Signature::Class {
            primary_constructor: Some(parameters),
            ..
        } = &item.signature
        else {
            return;
        };
        for parameter in parameters.iter() {
            let ty = match &parameter.type_ref {
                Some(written) => hir::written_type(self.db, self.file, self.location(id), written),
                None => Ty::Unknown,
            };
            let mut text = self.annotation_type(&ty);
            if parameter.vararg {
                text.push_str("[]");
            }
            let default = match parameter.has_default {
                true => format!(
                    " default {}",
                    self.annotation_default(&ty, parameter.vararg)
                ),
                false => String::new(),
            };
            let offset = self
                .property_named(id, parameter.name)
                .map_or(self.name_offset(id), |property| self.name_offset(property));
            out.push(line(
                format!("{text} {}(){default};", parameter.name),
                Some(offset),
            ));
        }
    }

    fn annotation_type(&self, ty: &Ty) -> String {
        if let Ty::Class(class) = ty {
            match self.qualified_name(class.class).as_str() {
                "kotlin.reflect.KClass" => return "java.lang.Class<?>".to_owned(),
                "kotlin.Array" => {
                    if let Some(element) = class.arguments.first() {
                        return format!("{}[]", self.annotation_type(element));
                    }
                }
                _ => {}
            }
        }
        self.result_type(ty, None)
    }

    /// Any value of the type: only that there is a default matters.
    fn annotation_default(&self, ty: &Ty, vararg: bool) -> String {
        let text = self.annotation_type(ty);
        if vararg || text.ends_with("[]") {
            return "{}".to_owned();
        }
        match text.as_str() {
            "java.lang.String" => "\"\"".to_owned(),
            "java.lang.Class<?>" => "java.lang.Object.class".to_owned(),
            "boolean" => "false".to_owned(),
            "int" | "long" | "short" | "byte" | "char" | "float" | "double" => "0".to_owned(),
            _ => {
                let Ty::Class(class) = ty else {
                    return "null".to_owned();
                };
                let tree = item_tree(self.db, class.class.container);
                let item = tree.item(class.class.item);
                let entry = item
                    .children
                    .iter()
                    .map(|child| tree.item(*child))
                    .find(|child| child.kind == ItemKind::EnumEntry);
                match (item.kind, entry) {
                    (_, Some(entry)) => format!("{text}.{}", entry.name),
                    (ItemKind::Class(ClassKind::Annotation), _) => format!("@{text}"),
                    _ => "null".to_owned(),
                }
            }
        }
    }

    fn property_named(&self, class: ItemId, name: Name) -> Option<ItemId> {
        self.tree
            .named(Some(class), name)
            .iter()
            .copied()
            .find(|id| matches!(self.tree.item(*id).kind, ItemKind::Property { .. }))
    }

    /// ` extends A implements B, C`
    fn supertypes(&self, id: ItemId, kind: ClassKind) -> String {
        let mut superclass = None;
        let mut interfaces = Vec::new();
        let own = self.types.self_type(self.location(id));
        for supertype in self.types.direct_supertypes(&own) {
            let name = self.qualified_name(supertype.class);
            if matches!(
                name.as_str(),
                "kotlin.Any" | "java.lang.Object" | "kotlin.Enum" | "kotlin.Annotation"
            ) {
                continue;
            }
            let tree = item_tree(self.db, supertype.class.container);
            let is_interface = matches!(
                tree.item(supertype.class.item).kind,
                ItemKind::Class(ClassKind::Interface | ClassKind::Annotation)
            );
            let text = self.result_type(&Ty::Class(supertype), None);
            match is_interface {
                true => interfaces.push(text),
                false => superclass = Some(text),
            }
        }
        if !self.types.hierarchy_complete(self.location(id)) {
            // Something it inherits from isn't known: neither is what it has.
            match kind {
                ClassKind::Interface => interfaces.push(UNKNOWN_TYPE.to_owned()),
                ClassKind::Enum => interfaces.push(UNKNOWN_TYPE.to_owned()),
                _ if superclass.is_none() => superclass = Some(UNKNOWN_TYPE.to_owned()),
                _ => {}
            }
        }
        let mut text = superclass
            .filter(|_| kind != ClassKind::Interface)
            .map(|class| format!(" extends {class}"))
            .unwrap_or_default();
        if !interfaces.is_empty() {
            text.push_str(match kind {
                ClassKind::Interface => " extends ",
                _ => " implements ",
            });
            text.push_str(&interfaces.join(", "));
        }
        text
    }

    fn constructors(&self, class: ItemId, out: &mut Vec<StubLine>) {
        let item = self.tree.item(class);
        let before = out.len();
        let hides_constructors =
            item.modifiers.contains(Modifiers::SEALED) || item.modifiers.contains(Modifiers::VALUE);
        let mut has_empty = false;
        let mut without_arguments = None;
        for constructor in self.types.constructors(self.location(class)) {
            let Callable::Constructor { declaration, .. } = constructor else {
                continue;
            };
            let Some(signature) = self.types.signature(constructor) else {
                continue;
            };
            let node = match declaration {
                Some(declaration) => self.node(declaration.item),
                None => self
                    .node(class)
                    .and_then(ClassDeclaration::cast)
                    .and_then(ClassDeclaration::primary_constructor)
                    .map(|constructor| constructor.syntax()),
            };
            let visibility = match (declaration, node) {
                _ if hides_constructors => Visibility::Private,
                (Some(declaration), _) => self.tree.item(declaration.item).visibility,
                (None, Some(node)) => self.written_visibility(node),
                (None, None) => Visibility::Public,
            };
            let annotations = node.map(|node| self.annotations(node)).unwrap_or_default();
            let takes_value_class = signature
                .parameters
                .iter()
                .any(|parameter| self.is_value_class(&parameter.ty));
            if takes_value_class || annotations.iter().any(|one| one.name == "JvmSynthetic") {
                continue;
            }
            let modifiers = match visibility {
                Visibility::Private => "private ",
                Visibility::Protected => "protected ",
                _ => "public ",
            };
            let written = match (declaration, &item.signature) {
                (Some(declaration), _) => match &self.tree.item(declaration.item).signature {
                    Signature::Function { parameters, .. } => &parameters[..],
                    _ => &[],
                },
                (
                    None,
                    Signature::Class {
                        primary_constructor: Some(parameters),
                        ..
                    },
                ) => &parameters[..],
                _ => &[],
            };
            let parameters = self.parameters(&signature, written, &[], node);
            let offset = declaration.map_or(self.name_offset(class), |declaration| {
                self.name_offset(declaration.item)
            });
            has_empty |= parameters.is_empty();
            let all_default =
                !parameters.is_empty() && parameters.iter().all(|parameter| parameter.has_default);
            if declaration.is_none() && all_default && visibility != Visibility::Private {
                without_arguments = Some((modifiers, offset));
            }
            let overloads = annotations.iter().any(|one| one.name == "JvmOverloads");
            if overloads && all_default {
                has_empty = true;
            }
            self.write_overloads(
                Function {
                    name: item.name.to_string(),
                    modifiers: modifiers.to_owned(),
                    generics: String::new(),
                    result: None,
                    parameters,
                    throws: self.throws(&annotations, None, class),
                    offset,
                    body: "{}",
                },
                overloads,
                out,
            );
        }
        if let Some((modifiers, offset)) = without_arguments
            && !has_empty
        {
            out.push(line(
                format!("{modifiers}{}() {{}}", item.name),
                Some(offset),
            ));
        }
        if out.len() == before {
            // None Java can call: without one, Java would add its own.
            out.push(line(format!("private {}() {{}}", item.name), None));
        }
    }

    /// The visibility the modifiers of `node` write.
    fn written_visibility(&self, node: SyntaxNode<'_>) -> Visibility {
        let Some(modifiers) = named_children(node).find(|child| child.kind() == "modifiers") else {
            return Visibility::Public;
        };
        named_children(modifiers)
            .filter(|child| child.kind() == "visibility_modifier")
            .find_map(|word| match self.parse.text_of(word) {
                "private" => Some(Visibility::Private),
                "protected" => Some(Visibility::Protected),
                "internal" => Some(Visibility::Internal),
                _ => None,
            })
            .unwrap_or(Visibility::Public)
    }

    /// `component1()`… and `copy(…)`.
    fn data_members(&self, class: ItemId, out: &mut Vec<StubLine>) {
        let item = self.tree.item(class);
        let constructor = Callable::Constructor {
            class: self.location(class),
            declaration: None,
        };
        let (
            Some(signature),
            Signature::Class {
                primary_constructor: Some(written),
                ..
            },
        ) = (self.types.signature(constructor), &item.signature)
        else {
            return;
        };
        for (position, parameter) in signature.parameters.iter().enumerate() {
            let Some(property) = self.property_named(class, parameter.name) else {
                continue;
            };
            let visibility = match self.tree.item(property).visibility {
                Visibility::Private | Visibility::Internal => continue,
                Visibility::Protected => "protected",
                _ => "public",
            };
            if self.is_value_class(&parameter.ty) {
                continue;
            }
            let written = written
                .get(position)
                .and_then(|parameter| parameter.type_ref.as_deref());
            out.push(line(
                format!(
                    "{visibility} final {} component{}() {{ throw null; }}",
                    self.result_type(&parameter.ty, written),
                    position + 1
                ),
                Some(self.name_offset(property)),
            ));
        }
        if signature
            .parameters
            .iter()
            .any(|parameter| self.is_value_class(&parameter.ty))
        {
            return;
        }
        let parameters = self.parameters(&signature, written, &[], None);
        let parameters: Vec<String> = parameters.into_iter().map(|one| one.text).collect();
        out.push(line(
            format!(
                "public final {} copy({}) {{ throw null; }}",
                self.result_type(&Ty::Class(self.types.self_type(self.location(class))), None),
                parameters.join(", ")
            ),
            Some(self.name_offset(class)),
        ));
    }

    /// What `class A(b: B) : B by b` implements by handing over to `b`.
    fn delegated_members(&self, class: ItemId, out: &mut Vec<StubLine>) {
        let own = self.types.self_type(self.location(class));
        let supertypes = self.types.all_supertypes(&own);
        for member in self.types.unimplemented_members(self.location(class)) {
            let tree = item_tree(self.db, member.container);
            let item = tree.item(member.item);
            let Some(holder) = supertypes
                .iter()
                .find(|supertype| {
                    supertype.class.container == member.container
                        && Some(supertype.class.item) == item.parent
                })
                .map(class_substitution)
            else {
                continue;
            };
            let offset = Some(self.name_offset(class));
            match item.kind {
                ItemKind::Function => {
                    let Some(signature) = self.types.signature(Callable::Function(member)) else {
                        continue;
                    };
                    self.delegated_function(member, item, &signature, &holder, offset, out);
                }
                ItemKind::Property { mutable } => {
                    let ty = self.types.property_type(member).substitute(&holder);
                    let name = match self.mapped_property(member) {
                        Some(name) => name.to_owned(),
                        None => getter_name(item.name.as_str()),
                    };
                    out.push(line(
                        format!(
                            "public {} {name}() {{ throw null; }}",
                            self.result_type(&ty, None)
                        ),
                        offset,
                    ));
                    if mutable {
                        out.push(line(
                            format!(
                                "public void {}({} value) {{ throw null; }}",
                                setter_name(item.name.as_str()),
                                self.parameter_type(&ty, None)
                            ),
                            offset,
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    fn delegated_function(
        &self,
        member: ItemLocation,
        item: &Item,
        signature: &CallableSignature,
        holder: &Substitution,
        offset: Option<u32>,
        out: &mut Vec<StubLine>,
    ) {
        if signature
            .parameters
            .iter()
            .any(|parameter| self.is_value_class(&parameter.ty))
        {
            return;
        }
        let parameters: Vec<String> = signature
            .receiver
            .iter()
            .chain(signature.parameters.iter().map(|parameter| &parameter.ty))
            .enumerate()
            .map(|(position, ty)| {
                format!(
                    "{} p{position}",
                    self.parameter_type(&ty.substitute(holder), None)
                )
            })
            .collect();
        let result = match self.is_unit(&signature.result) {
            true => "void".to_owned(),
            false => self.result_type(&signature.result.substitute(holder), None),
        };
        let mut generics = self.type_parameters_of(member);
        if !generics.is_empty() {
            generics.push(' ');
        }
        let name = self.mapped_function(member).unwrap_or(item.name.as_str());
        out.push(line(
            format!(
                "public {generics}{result} {name}({}) {{ throw null; }}",
                parameters.join(", ")
            ),
            offset,
        ));
    }

    // ---- Functions ----

    fn function(&self, id: ItemId, is_static: bool, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let top_level = item.parent.is_none();
        let hidden = match item.visibility {
            Visibility::Private => true,
            Visibility::Internal => !top_level,
            _ => false,
        };
        if hidden || self.is_hidden(id) {
            return;
        }
        if item.modifiers.contains(Modifiers::INLINE)
            && item.type_parameters.iter().any(|one| one.reified)
        {
            return;
        }
        let Some(node) = self.node(id) else {
            return;
        };
        let annotations = self.annotations(node);
        if annotations.iter().any(|one| one.name == "JvmSynthetic") {
            return;
        }
        let Some(signature) = self.types.signature(Callable::Function(self.location(id))) else {
            return;
        };
        let jvm_name = self.jvm_name(&annotations, None);
        let takes_value_class = signature
            .receiver
            .iter()
            .chain(signature.parameters.iter().map(|parameter| &parameter.ty))
            .any(|ty| self.is_value_class(ty));
        let gives_value_class = !top_level && self.is_value_class(&signature.result);
        if (takes_value_class || gives_value_class) && jvm_name.is_none() {
            return;
        }
        let overridden = overridden_directly(self.db, self.location(id));
        let name = jvm_name
            .or_else(|| {
                overridden
                    .iter()
                    .find_map(|one| self.mapped_function(*one))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| item.name.to_string());
        if !is_java_name(&name) {
            return;
        }
        let overridden: Vec<Arc<CallableSignature>> = overridden
            .iter()
            .filter_map(|one| self.types.signature(Callable::Function(*one)))
            .collect();
        let Signature::Function {
            receiver,
            parameters: written,
            return_type,
        } = &item.signature
        else {
            return;
        };
        let suppress = self.suppresses_wildcards(node);
        let boxed: Vec<bool> = (0..signature.parameters.len())
            .map(|position| {
                overridden.iter().any(|one| {
                    one.parameters
                        .get(position)
                        .is_some_and(|parameter| is_generic(&parameter.ty))
                })
            })
            .collect();
        let mut parameters = self.parameters(&signature, written, &boxed, Some(node));
        if let Some(ty) = &signature.receiver {
            let place = if suppress {
                Place::Result
            } else {
                Place::Parameter
            };
            let text = self.java_type(ty, receiver.as_deref(), place, 0);
            parameters.insert(
                0,
                Parameter {
                    text: format!("{text} $this${}", item.name),
                    has_default: false,
                },
            );
        }
        let result_is_generic = overridden.iter().any(|one| is_generic(&one.result));
        // Neither a type nor an expression to infer one from.
        let is_unwritten_unit = return_type.is_none() && !has_expression_body(node);
        let mut result = match &signature.result {
            _ if is_unwritten_unit && !result_is_generic => "void".to_owned(),
            ty if self.is_unit(ty) && !result_is_generic => "void".to_owned(),
            ty if result_is_generic => {
                self.boxed_type(ty, return_type.as_deref(), Place::Result, 0)
            }
            ty => self.result_type(ty, return_type.as_deref()),
        };
        if item.modifiers.contains(Modifiers::SUSPEND) {
            let inner =
                self.boxed_type(&signature.result, return_type.as_deref(), Place::Result, 0);
            let taken = match &signature.result {
                Ty::Nothing { .. } => "?".to_owned(),
                _ => format!("? super {inner}"),
            };
            parameters.push(Parameter {
                text: format!("kotlin.coroutines.Continuation<{taken}> $completion"),
                has_default: false,
            });
            result = "java.lang.Object".to_owned();
        }
        let is_static = is_static || self.is_static_of_object(item, &annotations);
        let has_body = named_children(node).any(|child| child.kind() == "function_body");
        let (modifiers, body) = self.member_modifiers(id, is_static, has_body);
        let mut generics = self.type_parameters(id);
        if !generics.is_empty() {
            generics.push(' ');
        }
        self.write_overloads(
            Function {
                name,
                modifiers,
                generics,
                result: Some(result),
                parameters,
                throws: self.throws(&annotations, None, id),
                offset: self.name_offset(id),
                body,
            },
            annotations.iter().any(|one| one.name == "JvmOverloads"),
            out,
        );
    }

    /// `@JvmStatic` in an `object`. In a companion object the static one is
    /// its outer class's, written there.
    fn is_static_of_object(&self, item: &Item, annotations: &[Written<'_>]) -> bool {
        item.parent
            .is_some_and(|parent| self.tree.item(parent).kind == ItemKind::Class(ClassKind::Object))
            && annotations.iter().any(|one| one.name == "JvmStatic")
    }

    /// `public static `, `protected abstract `, … and what stands for the
    /// body.
    fn member_modifiers(
        &self,
        id: ItemId,
        is_static: bool,
        has_body: bool,
    ) -> (String, &'static str) {
        let item = self.tree.item(id);
        let mut modifiers = self.deprecated(id);
        modifiers.push_str(match item.visibility {
            Visibility::Protected => "protected ",
            _ => "public ",
        });
        let in_interface = item.parent.is_some_and(|parent| {
            self.tree.item(parent).kind == ItemKind::Class(ClassKind::Interface)
        });
        if is_static {
            modifiers.push_str("static ");
        } else if in_interface && has_body {
            modifiers.push_str("default ");
        } else if in_interface || item.modifiers.contains(Modifiers::ABSTRACT) {
            modifiers.push_str("abstract ");
            return (modifiers, ";");
        } else if self.is_final(id) {
            modifiers.push_str("final ");
        }
        (modifiers, "{ throw null; }")
    }

    /// Whether nothing can override a member. One of a class that isn't
    /// `open` either is left out: a compiler plugin may open both.
    fn is_final(&self, id: ItemId) -> bool {
        let item = self.tree.item(id);
        let written_final = self.node(id).is_some_and(|node| {
            named_children(node)
                .filter(|child| child.kind() == "modifiers")
                .flat_map(|modifiers| named_children(modifiers).collect::<Vec<_>>())
                .any(|word| self.parse.text_of(word) == "final")
        });
        written_final && !item.modifiers.contains(Modifiers::OPEN)
    }

    fn write_overloads(&self, function: Function<'_>, overloads: bool, out: &mut Vec<StubLine>) {
        let defaults = function
            .parameters
            .iter()
            .filter(|parameter| parameter.has_default)
            .count();
        let dropped = if overloads { defaults } else { 0 };
        for drop in 0..=dropped {
            // The last `drop` parameters with a default are left out.
            let mut to_keep = defaults - drop;
            let parameters: Vec<&str> = function
                .parameters
                .iter()
                .filter(|parameter| {
                    if !parameter.has_default {
                        return true;
                    }
                    let keep = to_keep > 0;
                    to_keep = to_keep.saturating_sub(1);
                    keep
                })
                .map(|parameter| parameter.text.as_str())
                .collect();
            // `f(vararg bounds: Type, variance: KModifier? = null)` without
            // the last: what is an array before it isn't at the end.
            let parameters: Vec<String> = parameters
                .iter()
                .enumerate()
                .map(|(position, text)| match text.split_once("[/*vararg*/]") {
                    Some((ty, name)) if position + 1 == parameters.len() => {
                        format!("{ty}...{name}")
                    }
                    Some((ty, name)) => format!("{ty}[]{name}"),
                    None => (*text).to_owned(),
                })
                .collect();
            let result = match &function.result {
                Some(result) => format!("{result} "),
                None => String::new(),
            };
            let space = if function.body == ";" { "" } else { " " };
            out.push(line(
                format!(
                    "{}{}{result}{}({}){}{space}{}",
                    function.modifiers,
                    function.generics,
                    function.name,
                    parameters.join(", "),
                    function.throws,
                    function.body
                ),
                Some(function.offset),
            ));
        }
    }

    fn parameters(
        &self,
        signature: &CallableSignature,
        written: &[hir::Parameter],
        boxed: &[bool],
        node: Option<SyntaxNode<'_>>,
    ) -> Vec<Parameter> {
        let last = signature.parameters.len().saturating_sub(1);
        let suppresses = node.is_some_and(|node| self.suppresses_wildcards(node));
        let own: Vec<bool> = node
            .and_then(value_parameters)
            .map(|parameters| {
                named_children(parameters)
                    .filter(|child| matches!(child.kind(), "parameter" | "class_parameter"))
                    .map(|child| self.parse.text_of(child).contains(SUPPRESS_WILDCARDS))
                    .collect()
            })
            .unwrap_or_default();
        signature
            .parameters
            .iter()
            .enumerate()
            .map(|(position, parameter)| {
                let type_ref = written
                    .get(position)
                    .and_then(|parameter| parameter.type_ref.as_deref());
                let place = match suppresses || own.get(position) == Some(&true) {
                    true => Place::Result,
                    false => Place::Parameter,
                };
                let mut text = match boxed.get(position) {
                    Some(true) => self.boxed_type(&parameter.ty, type_ref, place, 0),
                    _ => self.java_type(&parameter.ty, type_ref, place, 0),
                };
                if parameter.vararg {
                    text.push_str(if position == last {
                        "..."
                    } else {
                        "[/*vararg*/]"
                    });
                }
                let name = match is_java_name(parameter.name.as_str()) {
                    true => parameter.name.to_string(),
                    false => format!("p{position}"),
                };
                Parameter {
                    text: format!("{text} {name}"),
                    has_default: parameter.has_default,
                }
            })
            .collect()
    }

    // ---- Properties ----

    fn property(&self, id: ItemId, is_static: bool, out: &mut Vec<StubLine>) {
        // A companion's fields are its outer class's.
        let in_companion = self.tree.item(id).parent.is_some_and(|parent| {
            self.tree.item(parent).kind == ItemKind::Class(ClassKind::CompanionObject)
        });
        if !in_companion {
            self.field(id, is_static, out);
        }
        self.accessors(id, is_static, out);
    }

    /// The field, when Java can reach it: `const val`, `@JvmField`,
    /// `lateinit var`.
    fn field(&self, id: ItemId, is_static: bool, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let ItemKind::Property { mutable } = item.kind else {
            return;
        };
        if item.visibility == Visibility::Private || !is_java_name(item.name.as_str()) {
            return;
        }
        let Some(node) = self.node(id) else {
            return;
        };
        let is_const = item.modifiers.contains(Modifiers::CONST);
        let is_lateinit = item.modifiers.contains(Modifiers::LATEINIT);
        let is_field = self
            .annotations(node)
            .iter()
            .any(|annotation| annotation.name == "JvmField");
        if !is_const && !is_field && !is_lateinit {
            return;
        }
        let in_object = item.parent.is_some_and(|parent| {
            matches!(
                self.tree.item(parent).kind,
                ItemKind::Class(ClassKind::Object | ClassKind::CompanionObject)
            )
        });
        let ty = self.types.property_type(self.location(id));
        let text = self.result_type(&ty, written_property_type(item));
        let mut modifiers = self.deprecated(id);
        let visibility = match is_lateinit {
            true => self.setter_visibility(id, node),
            false => item.visibility,
        };
        modifiers.push_str(match visibility {
            Visibility::Private => return,
            Visibility::Protected => "protected ",
            _ => "public ",
        });
        if is_static || in_object || is_const {
            modifiers.push_str("static ");
        }
        if !mutable {
            modifiers.push_str("final ");
        }
        let value = match is_const {
            true => self.constant(id, node, &text),
            false => match text.as_str() {
                "boolean" => "false".to_owned(),
                "int" | "long" | "short" | "byte" | "char" | "float" | "double" => "0".to_owned(),
                _ => "null".to_owned(),
            },
        };
        out.push(line(
            format!("{modifiers}{text} {} = {value};", item.name),
            Some(self.name_offset(id)),
        ));
    }

    /// The value of a `const val`: Java wants one it can compute (`case`
    /// labels, annotation arguments). One that isn't written as a literal is
    /// given a value of its own, for no two `case` labels to look the same.
    fn constant(&self, id: ItemId, node: SyntaxNode<'_>, java_type: &str) -> String {
        let written = PropertyDeclaration::cast(node)
            .and_then(|_| named_children(node).last())
            .map(|value| self.parse.text_of(value).trim());
        if let Some(value) = written
            && let Some(literal) = java_literal(value, java_type)
        {
            return literal;
        }
        let unique = self.unique_number(id);
        match java_type {
            "java.lang.String" => format!("\"semadex:{unique:08x}\""),
            "boolean" => "true".to_owned(),
            "byte" => format!("(byte) {}", unique % 128),
            "short" => format!("(short) {}", unique % 32768),
            "char" => format!("(char) {}", unique % 65536),
            "int" => format!("{}", unique & 0x7fff_ffff),
            "long" => format!("{unique}L"),
            "float" => format!("{}f", unique % 65536),
            "double" => format!("{unique}.0"),
            _ => "null".to_owned(),
        }
    }

    fn unique_number(&self, id: ItemId) -> u32 {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = rustc_hash::FxHasher::default();
        self.tree.package.to_string().hash(&mut hasher);
        self.name_offset(id).hash(&mut hasher);
        self.tree.item(id).name.as_str().hash(&mut hasher);
        (hasher.finish() >> 16) as u32
    }

    fn accessors(&self, id: ItemId, is_static: bool, out: &mut Vec<StubLine>) {
        let item = self.tree.item(id);
        let ItemKind::Property { mutable } = item.kind else {
            return;
        };
        let top_level = item.parent.is_none();
        let hidden = match item.visibility {
            Visibility::Private => true,
            Visibility::Internal => !top_level,
            _ => false,
        };
        if hidden || self.is_hidden(id) || item.modifiers.contains(Modifiers::CONST) {
            return;
        }
        let Some(node) = self.node(id) else {
            return;
        };
        let annotations = self.annotations(node);
        if annotations.iter().any(|one| one.name == "JvmField") {
            return;
        }
        let is_static = is_static || self.is_static_of_object(item, &annotations);
        let ty = self.types.property_type(self.location(id));
        if self.is_value_class(&ty) && !top_level {
            return;
        }
        let receiver = self.types.property_receiver(self.location(id));
        if receiver.as_ref().is_some_and(|ty| self.is_value_class(ty)) {
            return;
        }
        let written = written_property_type(item);
        let written_receiver = match &item.signature {
            Signature::Property { receiver, .. } => receiver.as_deref(),
            _ => None,
        };
        let overridden = overridden_directly(self.db, self.location(id));
        let is_boxed = overridden
            .iter()
            .any(|one| is_generic(&self.types.property_type(*one)));
        let accessors = PropertyDeclaration::cast(node)
            .map(PropertyDeclaration::accessors)
            .unwrap_or_default();
        let accessor = |kind: &str| accessors.iter().copied().find(|node| node.kind() == kind);
        let mut generics = self.type_parameters(id);
        if !generics.is_empty() {
            generics.push(' ');
        }
        let receiver_parameter = receiver.map(|ty| {
            format!(
                "{} $this${}",
                self.parameter_type(&ty, written_receiver),
                item.name
            )
        });

        let getter = accessor("getter");
        let getter_annotations = getter
            .map(|node| self.annotations(node))
            .unwrap_or_default();
        let getter_hidden = is_synthetic(&annotations, &getter_annotations, "get");
        let name = self
            .jvm_name(&annotations, Some("get"))
            .or_else(|| self.jvm_name(&getter_annotations, None))
            .or_else(|| {
                overridden
                    .iter()
                    .find_map(|one| self.mapped_property(*one))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| getter_name(item.name.as_str()));
        if !getter_hidden && is_java_name(&name) {
            let has_body = getter.is_some();
            let (modifiers, body) = self.member_modifiers(id, is_static, has_body);
            let result = match is_boxed {
                true => self.boxed_type(&ty, written, Place::Result, 0),
                false => self.result_type(&ty, written),
            };
            let mut throws = self.throws(&annotations, Some("get"), id);
            if throws.is_empty() {
                throws = self.throws(&getter_annotations, None, id);
            }
            let space = if body == ";" { "" } else { " " };
            out.push(line(
                format!(
                    "{modifiers}{generics}{result} {name}({}){throws}{space}{body}",
                    receiver_parameter.as_deref().unwrap_or("")
                ),
                Some(self.name_offset(id)),
            ));
        }

        if !mutable {
            return;
        }
        let setter = accessor("setter");
        let visibility = self.setter_visibility(id, node);
        if visibility == Visibility::Private || (visibility == Visibility::Internal && !top_level) {
            return;
        }
        let setter_annotations = setter
            .map(|node| self.annotations(node))
            .unwrap_or_default();
        if is_synthetic(&annotations, &setter_annotations, "set") {
            return;
        }
        let name = self
            .jvm_name(&annotations, Some("set"))
            .or_else(|| self.jvm_name(&setter_annotations, None))
            .unwrap_or_else(|| setter_name(item.name.as_str()));
        if !is_java_name(&name) {
            return;
        }
        let has_body = getter.is_some() || setter.is_some();
        let (mut modifiers, body) = self.member_modifiers(id, is_static, has_body);
        if visibility == Visibility::Protected {
            modifiers = modifiers.replacen("public ", "protected ", 1);
        }
        let value = match is_boxed {
            true => self.boxed_type(&ty, written, Place::Parameter, 0),
            false => self.parameter_type(&ty, written),
        };
        let receiver = receiver_parameter
            .map(|text| format!("{text}, "))
            .unwrap_or_default();
        let space = if body == ";" { "" } else { " " };
        out.push(line(
            format!("{modifiers}{generics}void {name}({receiver}{value} value){space}{body}"),
            Some(self.name_offset(id)),
        ));
    }

    /// Who may set the property: what `private set` says, or who may read it.
    fn setter_visibility(&self, id: ItemId, node: SyntaxNode<'_>) -> Visibility {
        let own = self.tree.item(id).visibility;
        let setter = PropertyDeclaration::cast(node)
            .map(PropertyDeclaration::accessors)
            .unwrap_or_default()
            .into_iter()
            .find(|accessor| accessor.kind() == "setter");
        match setter.map(|setter| self.written_visibility(setter)) {
            None | Some(Visibility::Public) => own,
            Some(written) => written,
        }
    }

    // ---- What is on any declaration ----

    fn deprecated(&self, id: ItemId) -> String {
        match self.tree.item(id).modifiers.contains(Modifiers::DEPRECATED) {
            true => "@java.lang.Deprecated ".to_owned(),
            false => String::new(),
        }
    }

    /// `@Deprecated(level = HIDDEN)`: compiled as synthetic.
    fn is_hidden(&self, id: ItemId) -> bool {
        self.tree
            .deprecation(id)
            .is_some_and(|deprecation| deprecation.level == DeprecationLevel::Hidden)
    }

    fn type_parameters(&self, id: ItemId) -> String {
        self.type_parameters_of(self.location(id))
    }

    /// `<T extends java.lang.Comparable<T>, R>`
    fn type_parameters_of(&self, owner: ItemLocation) -> String {
        let tree = item_tree(self.db, owner.container);
        let declared = &tree.item(owner.item).type_parameters;
        if declared.is_empty() {
            return String::new();
        }
        let texts: Vec<String> = declared
            .iter()
            .enumerate()
            .map(|(index, declared)| {
                let parameter = hir_parameter(owner, index);
                let bounds: Vec<String> = self
                    .types
                    .type_parameter_bounds(parameter)
                    .iter()
                    .map(|bound| self.boxed_type(bound, None, Place::Result, 0))
                    .filter(|bound| bound != "java.lang.Object")
                    .collect();
                match bounds.is_empty() {
                    true => declared.name.to_string(),
                    false => format!("{} extends {}", declared.name, bounds.join(" & ")),
                }
            })
            .collect();
        format!("<{}>", texts.join(", "))
    }

    // ---- Types ----

    fn result_type(&self, ty: &Ty, written: Option<&TypeRef>) -> String {
        self.java_type(ty, written, Place::Result, 0)
    }

    fn parameter_type(&self, ty: &Ty, written: Option<&TypeRef>) -> String {
        self.java_type(ty, written, Place::Parameter, 0)
    }

    /// `int` for an `Int` that can't be null, the class for anything else.
    fn java_type(&self, ty: &Ty, written: Option<&TypeRef>, place: Place, depth: usize) -> String {
        if let Ty::Class(class) = ty
            && class.nullability == Nullability::NotNull
            && let Some(primitive) = primitive(&self.qualified_name(class.class))
        {
            return primitive.to_owned();
        }
        self.boxed_type(ty, written, place, depth)
    }

    fn boxed_type(&self, ty: &Ty, written: Option<&TypeRef>, place: Place, depth: usize) -> String {
        if depth > MAX_TYPE_DEPTH {
            return UNKNOWN_TYPE.to_owned();
        }
        match ty {
            Ty::Class(class) => self.class_type(class, written, place, depth),
            Ty::TypeParameter { parameter, .. } => {
                let tree = item_tree(self.db, parameter.owner.container);
                tree.item(parameter.owner.item)
                    .type_parameters
                    .get(parameter.index as usize)
                    .map_or(UNKNOWN_TYPE.to_owned(), |declared| {
                        declared.name.to_string()
                    })
            }
            Ty::Function(function) => self.function_type(function, written, place, depth),
            Ty::Nothing { .. } => "java.lang.Void".to_owned(),
            Ty::Unknown | Ty::Error => UNKNOWN_TYPE.to_owned(),
        }
    }

    fn class_type(
        &self,
        class: &ClassType,
        written: Option<&TypeRef>,
        place: Place,
        depth: usize,
    ) -> String {
        let name = self.qualified_name(class.class);
        if let Some(element) = name
            .strip_prefix("kotlin.")
            .and_then(|name| name.strip_suffix("Array"))
            && !element.is_empty()
            && let Some(primitive) = primitive(&format!("kotlin.{element}"))
        {
            return format!("{primitive}[]");
        }
        let arguments = written_arguments(written, &class_last_name(self.db, class.class));
        if name == "kotlin.Array" {
            let element = match class.arguments.first() {
                None | Some(Ty::Unknown) => "java.lang.Object".to_owned(),
                Some(element) => {
                    let written = match arguments.and_then(|arguments| arguments.first()) {
                        Some(TypeArgument::Type { type_ref, .. }) => Some(&**type_ref),
                        _ => None,
                    };
                    self.boxed_type(element, written, place, depth + 1)
                }
            };
            return format!("{element}[]");
        }
        if self.is_value_class(&Ty::Class(class.clone())) && depth == 0 {
            // Compiled as what it holds, or boxed: not worth telling apart.
            return UNKNOWN_TYPE.to_owned();
        }
        let java = java_class(&name).map_or(name, str::to_owned);
        if class.arguments.is_empty() {
            return java;
        }
        let tree = item_tree(self.db, class.class.container);
        let declared = &tree.item(class.class.item).type_parameters;
        let texts: Vec<String> = class
            .arguments
            .iter()
            .enumerate()
            .map(|(index, argument)| {
                let declared = declared
                    .get(index)
                    .map_or(Variance::Invariant, |declared| declared.variance);
                self.type_argument(
                    argument,
                    arguments.and_then(|arguments| arguments.get(index)),
                    arguments.is_some(),
                    declared,
                    place,
                    depth,
                )
            })
            .collect();
        format!("{java}<{}>", texts.join(", "))
    }

    fn type_argument(
        &self,
        argument: &Ty,
        written: Option<&TypeArgument>,
        is_written: bool,
        declared: Variance,
        place: Place,
        depth: usize,
    ) -> String {
        let (used, type_ref) = match written {
            Some(TypeArgument::Star) => return "?".to_owned(),
            Some(TypeArgument::Type { variance, type_ref }) => (*variance, Some(&**type_ref)),
            None => (Variance::Invariant, None),
        };
        if argument.is_unknown() && !is_written {
            // `*`, or not known: with an inferred type there's no telling.
            return "?".to_owned();
        }
        let from_declaration = used == Variance::Invariant;
        let variance = match from_declaration {
            true => declared,
            false => used,
        };
        // Wildcards the declaration of the class asks for stop where an
        // argument has to be exact.
        let inner_place = match variance {
            Variance::Invariant => Place::Result,
            _ => place,
        };
        let text = self.boxed_type(argument, type_ref, inner_place, depth + 1);
        if from_declaration && place == Place::Result {
            return text;
        }
        match variance {
            Variance::Invariant => text,
            Variance::Out if from_declaration && self.is_final_type(argument) => text,
            Variance::Out => format!("? extends {text}"),
            Variance::In if from_declaration && text == "java.lang.Object" => text,
            Variance::In => format!("? super {text}"),
        }
    }

    fn function_type(
        &self,
        function: &FunctionType,
        written: Option<&TypeRef>,
        place: Place,
        depth: usize,
    ) -> String {
        let (receiver, parameters, result) = match written {
            Some(TypeRef::Function {
                receiver,
                parameters,
                result,
                ..
            }) => (receiver.as_deref(), &parameters[..], Some(&**result)),
            _ => (None, &[][..], None),
        };
        let mut takes: Vec<(&Ty, Option<&TypeRef>)> = Vec::new();
        if let Some(ty) = &function.receiver {
            takes.push((ty, receiver));
        }
        for (position, ty) in function.parameters.iter().enumerate() {
            takes.push((ty, parameters.get(position).map(|written| &**written)));
        }
        let mut texts: Vec<String> = takes
            .iter()
            .map(|(ty, written)| {
                let text = self.boxed_type(ty, *written, place, depth + 1);
                match place == Place::Parameter && text != "java.lang.Object" {
                    true => format!("? super {text}"),
                    false => text,
                }
            })
            .collect();
        let mut arity = takes.len();
        let gives = self.boxed_type(&function.result, result, place, depth + 1);
        let wild = place == Place::Parameter;
        if function.suspend {
            arity += 1;
            texts.push(match wild {
                true => format!("? super kotlin.coroutines.Continuation<? super {gives}>"),
                false => format!("kotlin.coroutines.Continuation<? super {gives}>"),
            });
            texts.push(if wild { "?" } else { "java.lang.Object" }.to_owned());
        } else {
            texts.push(match wild && !self.is_final_type(&function.result) {
                true => format!("? extends {gives}"),
                false => gives,
            });
        }
        format!("kotlin.jvm.functions.Function{arity}<{}>", texts.join(", "))
    }

    fn is_unit(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Class(class) if class.nullability != Nullability::Nullable
            && self.qualified_name(class.class) == "kotlin.Unit")
    }

    /// Whether nothing but itself is of the type: `? extends String` is
    /// `String`.
    fn is_final_type(&self, ty: &Ty) -> bool {
        let Ty::Class(class) = ty else {
            return false;
        };
        let name = self.qualified_name(class.class);
        if name == "kotlin.Array" {
            return class
                .arguments
                .first()
                .is_some_and(|element| self.is_final_type(element));
        }
        let tree = item_tree(self.db, class.class.container);
        let item = tree.item(class.class.item);
        let modifiers = item.modifiers;
        match item.kind {
            ItemKind::Class(ClassKind::Class) if modifiers.contains(Modifiers::PLATFORM) => {
                modifiers.contains(Modifiers::FINAL)
            }
            ItemKind::Class(ClassKind::Class) => {
                !(modifiers.contains(Modifiers::OPEN)
                    || modifiers.contains(Modifiers::ABSTRACT)
                    || modifiers.contains(Modifiers::SEALED))
            }
            ItemKind::Class(ClassKind::Interface | ClassKind::Annotation) => false,
            _ => true,
        }
    }

    fn is_value_class(&self, ty: &Ty) -> bool {
        let Ty::Class(class) = ty else {
            return false;
        };
        let tree = item_tree(self.db, class.class.container);
        tree.item(class.class.item)
            .modifiers
            .contains(Modifiers::VALUE)
    }

    /// `java.util.Map.Entry`, as Kotlin names it (`kotlin.collections.Map.Entry`).
    fn qualified_name(&self, class: ItemLocation) -> String {
        let class = hir::class_on_jvm(self.db, class);
        let tree = item_tree(self.db, class.container);
        let mut names = vec![tree.item(class.item).name.to_string()];
        let mut current = tree.item(class.item).parent;
        while let Some(parent) = current {
            let item = tree.item(parent);
            names.push(item.name.to_string());
            current = item.parent;
        }
        let package = tree.package.to_string();
        if !package.is_empty() {
            names.push(package);
        }
        names.reverse();
        names.join(".")
    }

    /// The class a member is declared in.
    fn owner(&self, member: ItemLocation) -> Option<String> {
        let tree = item_tree(self.db, member.container);
        let parent = tree.item(member.item).parent?;
        Some(self.qualified_name(ItemLocation {
            container: member.container,
            item: parent,
        }))
    }

    /// The Java method behind a property of a class Kotlin shares with Java:
    /// `size()` for `Collection.size`.
    fn mapped_property(&self, member: ItemLocation) -> Option<&'static str> {
        let tree = item_tree(self.db, member.container);
        let name = tree.item(member.item).name.to_string();
        let owners = self.with_overridden(member);
        owners.iter().find_map(|owner| {
            let in_collection = owner.starts_with("kotlin.collections.");
            match (name.as_str(), owner.as_str()) {
                ("size", _) if in_collection => Some("size"),
                ("keys", _) if in_collection => Some("keySet"),
                ("values", _) if in_collection => Some("values"),
                ("entries", _) if in_collection => Some("entrySet"),
                ("length", "kotlin.CharSequence") => Some("length"),
                _ => None,
            }
        })
    }

    fn mapped_function(&self, member: ItemLocation) -> Option<&'static str> {
        let tree = item_tree(self.db, member.container);
        let name = tree.item(member.item).name.to_string();
        let owners = self.with_overridden(member);
        owners
            .iter()
            .find_map(|owner| match (name.as_str(), owner.as_str()) {
                ("get", "kotlin.CharSequence") => Some("charAt"),
                ("removeAt", "kotlin.collections.MutableList") => Some("remove"),
                ("toInt", "kotlin.Number") => Some("intValue"),
                ("toLong", "kotlin.Number") => Some("longValue"),
                ("toShort", "kotlin.Number") => Some("shortValue"),
                ("toByte", "kotlin.Number") => Some("byteValue"),
                ("toFloat", "kotlin.Number") => Some("floatValue"),
                ("toDouble", "kotlin.Number") => Some("doubleValue"),
                _ => None,
            })
    }

    fn with_overridden(&self, member: ItemLocation) -> Vec<String> {
        std::iter::once(member)
            .chain(self.types.overridden(member))
            .filter_map(|one| self.owner(one))
            .collect()
    }
}

fn line(text: String, name_offset: Option<u32>) -> StubLine {
    StubLine { text, name_offset }
}

fn package_line(package: &str) -> Vec<StubLine> {
    match package.is_empty() {
        true => Vec::new(),
        false => vec![line(format!("package {package};"), None)],
    }
}

/// `= …` rather than `{ … }`.
fn value_parameters(callable: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let mut children = named_children(callable);
    children.find(|child| {
        matches!(
            child.kind(),
            "function_value_parameters" | "class_parameters"
        )
    })
}

fn has_expression_body(function: SyntaxNode<'_>) -> bool {
    named_children(function)
        .find(|child| child.kind() == "function_body")
        .is_some_and(|body| syntax::has_token(body, "="))
}

fn written_property_type(item: &Item) -> Option<&TypeRef> {
    match &item.signature {
        Signature::Property { type_ref, .. } => type_ref.as_deref(),
        _ => None,
    }
}

/// The type arguments written for the class named `name`: none when the type
/// is written some other way, as through a type alias.
fn written_arguments<'a>(written: Option<&'a TypeRef>, name: &str) -> Option<&'a [TypeArgument]> {
    let segment = match written? {
        TypeRef::Named { segments, .. } => segments.last()?,
        TypeRef::Qualified { classes, .. } => classes.last()?,
        _ => return None,
    };
    (segment.name.as_str() == name).then_some(&segment.arguments[..])
}

fn class_last_name(db: &dyn SourceDatabase, class: ItemLocation) -> String {
    item_tree(db, class.container)
        .item(class.item)
        .name
        .to_string()
}

fn hir_segment(name: &str) -> hir::TypeSegment {
    hir::TypeSegment {
        name: Name::new(name),
        arguments: Box::new([]),
    }
}

fn hir_parameter(owner: ItemLocation, index: usize) -> hir::TypeParameterId {
    hir::TypeParameterId {
        owner,
        index: index as u32,
    }
}

/// Whether a primitive standing for the type is boxed: an override of
/// `T get()` gives an `Integer`.
fn is_generic(ty: &Ty) -> bool {
    match ty {
        Ty::Class(class) => class.nullability != Nullability::NotNull,
        Ty::TypeParameter { .. } => true,
        _ => false,
    }
}

fn is_synthetic(property: &[Written<'_>], accessor: &[Written<'_>], target: &str) -> bool {
    property
        .iter()
        .any(|one| one.name == "JvmSynthetic" && one.target.as_deref() == Some(target))
        || accessor.iter().any(|one| one.name == "JvmSynthetic")
}

/// `isOpen` keeps its name, `issue` doesn't: a letter in lower case after
/// `is` makes another word.
fn starts_with_is(name: &str) -> bool {
    name.strip_prefix("is")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|next| !next.is_ascii_lowercase())
}

/// The class the top-level functions of a file are in: `@file:JvmName`'s, or `UtilsKt` for
/// `utils.kt`.
pub(crate) fn facade_name(parse: &Parse, stem: &str) -> Option<String> {
    let written = named_children(parse.root())
        .filter(|child| child.kind() == "file_annotation")
        .find_map(|annotation| {
            let text = parse.text_of(annotation);
            let rest = text.split_once("JvmName")?.1;
            let name = rest.split('"').nth(1)?;
            Some(name.to_owned())
        });
    if written.is_some() {
        return written.filter(|name| is_java_name(name));
    }
    let mut name = String::new();
    for (position, char) in stem.chars().enumerate() {
        match char {
            _ if position == 0 && char.is_ascii_digit() => {
                name.push('_');
                name.push(char);
            }
            _ if position == 0 => name.push(char.to_ascii_uppercase()),
            _ if char.is_alphanumeric() || char == '_' || char == '$' => name.push(char),
            _ => name.push('_'),
        }
    }
    Some(format!("{name}Kt"))
}

fn getter_name(property: &str) -> String {
    match starts_with_is(property) {
        true => property.to_owned(),
        false => format!("get{}", capitalized(property)),
    }
}

fn setter_name(property: &str) -> String {
    match property
        .strip_prefix("is")
        .filter(|_| starts_with_is(property))
    {
        Some(rest) => format!("set{rest}"),
        None => format!("set{}", capitalized(property)),
    }
}

fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn primitive(kotlin: &str) -> Option<&'static str> {
    Some(match kotlin {
        "kotlin.Int" => "int",
        "kotlin.Long" => "long",
        "kotlin.Short" => "short",
        "kotlin.Byte" => "byte",
        "kotlin.Char" => "char",
        "kotlin.Boolean" => "boolean",
        "kotlin.Float" => "float",
        "kotlin.Double" => "double",
        _ => return None,
    })
}

/// The Java class Kotlin has its own name for.
fn java_class(kotlin: &str) -> Option<&'static str> {
    let collection = kotlin.strip_prefix("kotlin.collections.");
    if let Some(name) = collection {
        return Some(match name.strip_prefix("Mutable").unwrap_or(name) {
            "Iterable" => "java.lang.Iterable",
            "Iterator" => "java.util.Iterator",
            "ListIterator" => "java.util.ListIterator",
            "Collection" => "java.util.Collection",
            "List" => "java.util.List",
            "Set" => "java.util.Set",
            "Map" => "java.util.Map",
            "Map.Entry" | "Map.MutableEntry" => "java.util.Map.Entry",
            _ => return None,
        });
    }
    Some(match kotlin {
        "kotlin.Any" => "java.lang.Object",
        "kotlin.String" => "java.lang.String",
        "kotlin.CharSequence" => "java.lang.CharSequence",
        "kotlin.Throwable" => "java.lang.Throwable",
        "kotlin.Cloneable" => "java.lang.Cloneable",
        "kotlin.Number" => "java.lang.Number",
        "kotlin.Comparable" => "java.lang.Comparable",
        "kotlin.Enum" => "java.lang.Enum",
        "kotlin.Annotation" => "java.lang.annotation.Annotation",
        "kotlin.Int" => "java.lang.Integer",
        "kotlin.Long" => "java.lang.Long",
        "kotlin.Short" => "java.lang.Short",
        "kotlin.Byte" => "java.lang.Byte",
        "kotlin.Char" => "java.lang.Character",
        "kotlin.Boolean" => "java.lang.Boolean",
        "kotlin.Float" => "java.lang.Float",
        "kotlin.Double" => "java.lang.Double",
        _ => return None,
    })
}

/// A Kotlin literal as Java writes it; `None` for anything else.
fn java_literal(kotlin: &str, java_type: &str) -> Option<String> {
    if java_type == "java.lang.String" {
        let inner = kotlin.strip_prefix('"')?.strip_suffix('"')?;
        let mut text = String::from("\"");
        let mut chars = inner.chars().peekable();
        while let Some(char) = chars.next() {
            match char {
                '\\' => match chars.next()? {
                    '$' => text.push('$'),
                    'u' => text.push_str("\\u"),
                    escaped => {
                        text.push('\\');
                        text.push(escaped);
                    }
                },
                '"' | '\n' => return None,
                '$' if chars
                    .peek()
                    .is_some_and(|next| *next == '{' || *next == '_' || next.is_alphabetic()) =>
                {
                    return None;
                }
                _ => text.push(char),
            }
        }
        text.push('"');
        return Some(text);
    }
    if java_type == "boolean" {
        return matches!(kotlin, "true" | "false").then(|| kotlin.to_owned());
    }
    if java_type == "char" {
        let is_char = kotlin.len() >= 3 && kotlin.starts_with('\'') && kotlin.ends_with('\'');
        return is_char.then(|| kotlin.replace("\\$", "$"));
    }
    let digits = kotlin.strip_prefix('-').unwrap_or(kotlin);
    let is_number = digits.starts_with(|char: char| char.is_ascii_digit())
        && digits
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '.'))
        && !digits.contains(['u', 'U']);
    if !is_number {
        return None;
    }
    Some(match java_type {
        "long" if !kotlin.ends_with('L') => format!("{kotlin}L"),
        "byte" | "short" => format!("({java_type}) ({kotlin})"),
        _ => kotlin.to_owned(),
    })
}

fn is_java_name(name: &str) -> bool {
    let mut chars = name.chars();
    let starts_well = chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_' || first == '$');
    starts_well
        && chars.all(|char| char.is_alphanumeric() || char == '_' || char == '$')
        && name != "_"
        && !JAVA_KEYWORDS.contains(&name)
}

const JAVA_KEYWORDS: [&str; 53] = [
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "goto",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "void",
    "volatile",
    "while",
];

#[cfg(test)]
mod tests {
    use base_db::fixture::Fixture;
    use expect_test::{Expect, expect};

    use crate::Analysis;

    /// The stubs of `/app/a/shapes.kt`, with the line of each name.
    fn check(kotlin: &str, expected: Expect) {
        let fixture = Fixture::with_mini_stdlib(&format!("//- /app/a/shapes.kt\n{kotlin}"));
        let analysis = Analysis {
            db: fixture.database.clone(),
        };
        let file = analysis
            .workspace_files()
            .unwrap()
            .into_iter()
            .find(|file| fixture.vfs.path(*file).ends_with("shapes.kt"))
            .unwrap();
        let source = fixture.vfs.contents(file).unwrap();
        let mut text = String::new();
        for stub in analysis.java_stubs(file, "shapes").unwrap().iter() {
            text.push_str(&format!("== {}\n", stub.path));
            for line in &stub.lines {
                text.push_str(&line.text);
                if let Some(offset) = line.name_offset {
                    let number = source[..offset as usize].matches('\n').count() + 1;
                    text.push_str(&format!(" //{number}"));
                }
                text.push('\n');
            }
        }
        expected.assert_eq(&text);
    }

    #[test]
    fn top_level_functions_and_properties() {
        check(
            r#"package a
const val LIMIT = 10
const val NAME: String = "x\$y"
const val LONGER = NAME + "z"
val names: List<String> = listOf()
var isOpen: Boolean = false
    private set
var isolated: Int? = 0
val Int.twice: Int get() = 2
private fun secret() {}
fun area(width: Int, height: Int?): Long = TODO()
fun Int.plusAll(vararg others: Int) {}
fun <T : Comparable<T>> largest(all: List<T>): T? = null
fun each(list: List<Number>, all: MutableList<Number>, block: (Number) -> Unit) {}
fun exact(one: List<@JvmSuppressWildcards Number>, other: List<Number>) {}
fun inferred() = names
inline fun <reified T> made(): T = TODO()
fun gone(): Missing = TODO()
"#,
            expect![[r#"
                == a/ShapesKt.java
                package a;
                public final class ShapesKt {
                private ShapesKt() {}
                public static final int LIMIT = 10; //2
                public static final java.lang.String NAME = "x$y"; //3
                public static final java.lang.String LONGER = "semadex:33f1d254"; //4
                public static java.util.List<java.lang.String> getNames() { throw null; } //5
                public static boolean isOpen() { throw null; } //6
                public static java.lang.Integer getIsolated() { throw null; } //8
                public static void setIsolated(java.lang.Integer value) { throw null; } //8
                public static int getTwice(int $this$twice) { throw null; } //9
                public static long area(int width, java.lang.Integer height) { throw null; } //11
                public static void plusAll(int $this$plusAll, int... others) { throw null; } //12
                public static <T extends java.lang.Comparable<T>> T largest(java.util.List<? extends T> all) { throw null; } //13
                public static void each(java.util.List<? extends java.lang.Number> list, java.util.List<java.lang.Number> all, kotlin.jvm.functions.Function1<? super java.lang.Number, kotlin.Unit> block) { throw null; } //14
                public static void exact(java.util.List<java.lang.Number> one, java.util.List<? extends java.lang.Number> other) { throw null; } //15
                public static java.util.List<java.lang.String> inferred() { throw null; } //16
                public static semadex.unknown.Type gone() { throw null; } //18
                }
            "#]],
        );
    }

    #[test]
    fn classes_and_their_members() {
        check(
            r#"package a
import java.io.IOException
interface Shape {
    val sides: Int
    fun area(): Int
    fun name(): String = "shape"
}
abstract class Base protected constructor(val id: Int, internal val hidden: Int) : Shape {
    protected abstract fun draw(times: Int)
    @JvmField val field: String = ""
    lateinit var later: String
    internal fun mangled() {}
    @Deprecated("no") open fun old() {}
    @get:JvmName("other") val renamed = 1
}
data class Point(val x: Int, var y: String? = null, private val z: Int = 0) {
    inner class Inner
    class Nested<out T>(val value: T)
}
open class All @JvmOverloads constructor(a: Int = 0, b: String, c: Int = 1)
class Defaults(val a: Int = 0)
sealed class Result2 { object Empty : Result2() }
class Same : Comparable<Same>, Comparator<Int> {
    override fun compare(a: Int, b: Int): Int = 0
}
"#,
            expect![[r#"
                == a/Shape.java
                package a;
                public interface Shape { //3
                public abstract int getSides(); //4
                public abstract int area(); //5
                public default java.lang.String name() { throw null; } //6
                }
                == a/Base.java
                package a;
                public abstract class Base implements a.Shape { //8
                protected Base(int id, int hidden) {} //8
                public int getId() { throw null; } //8
                protected abstract void draw(int times); //9
                public final java.lang.String field = null; //10
                public java.lang.String later = null; //11
                public java.lang.String getLater() { throw null; } //11
                public void setLater(java.lang.String value) { throw null; } //11
                @java.lang.Deprecated public void old() { throw null; } //13
                public int other() { throw null; } //14
                }
                == a/Point.java
                package a;
                public class Point { //16
                public Point(int x, java.lang.String y, int z) {} //16
                public int getX() { throw null; } //16
                public java.lang.String getY() { throw null; } //16
                public void setY(java.lang.String value) { throw null; } //16
                public final int component1() { throw null; } //16
                public final java.lang.String component2() { throw null; } //16
                public final a.Point copy(int x, java.lang.String y, int z) { throw null; } //16
                public class Inner { //17
                public Inner() {} //17
                }
                public static class Nested<T> { //18
                public Nested(T value) {} //18
                public T getValue() { throw null; } //18
                }
                }
                == a/All.java
                package a;
                public class All { //20
                public All(int a, java.lang.String b, int c) {} //20
                public All(int a, java.lang.String b) {} //20
                public All(java.lang.String b) {} //20
                }
                == a/Defaults.java
                package a;
                public class Defaults { //21
                public Defaults(int a) {} //21
                public Defaults() {} //21
                public int getA() { throw null; } //21
                }
                == a/Result2.java
                package a;
                public abstract class Result2 { //22
                private Result2() {} //22
                public static final class Empty extends a.Result2 { //22
                public static final Empty INSTANCE = null; //22
                private Empty() {}
                }
                }
                == a/Same.java
                package a;
                public class Same implements java.lang.Comparable<a.Same>, kotlin.Comparator<java.lang.Integer> { //23
                public Same() {} //23
                public int compare(java.lang.Integer a, java.lang.Integer b) { throw null; } //24
                }
            "#]],
        );
    }

    #[test]
    fn objects_companions_enums_and_annotations() {
        check(
            r#"package a
object Registry {
    const val SIZE = 1L
    @JvmStatic fun find(name: String): Any? = null
    fun other() {}
}
class Holder private constructor() {
    companion object {
        const val KEY = 'k'
        @JvmField val EMPTY = Holder()
        @JvmStatic fun of(): Holder = Holder()
        val plain = 1
        private val hidden = 2
    }
}
enum class Color(val rgb: Int) {
    RED(1), GREEN(2);
    fun mix(other: Color) = other
}
annotation class Marked(val name: String, val sizes: IntArray, val color: Color = Color.RED)
@JvmInline value class Id(val raw: Int)
fun takes(id: Id) {}
class Wrapper(val id: Id) { fun plain(): Int = 1 }
"#,
            expect![[r#"
                == a/Registry.java
                package a;
                public final class Registry { //2
                public static final Registry INSTANCE = null; //2
                private Registry() {}
                public static final long SIZE = 1L; //3
                public static java.lang.Object find(java.lang.String name) { throw null; } //4
                public void other() { throw null; } //5
                }
                == a/Holder.java
                package a;
                public class Holder { //7
                private Holder() {} //7
                public static final Companion Companion = null; //8
                public static final semadex.unknown.Type KEY = null; //9
                public static final a.Holder EMPTY = null; //10
                public static a.Holder of() { throw null; } //11
                public static final class Companion { //8
                private Companion() {}
                public a.Holder of() { throw null; } //11
                public int getPlain() { throw null; } //12
                }
                }
                == a/Color.java
                package a;
                public enum Color { //16
                RED, //17
                GREEN, //17
                ;
                public static kotlin.enums.EnumEntries<Color> getEntries() { throw null; } //16
                public int getRgb() { throw null; } //16
                public a.Color mix(a.Color other) { throw null; } //18
                }
                == a/Marked.java
                package a;
                public @interface Marked { //20
                java.lang.String name(); //20
                int[] sizes(); //20
                a.Color color() default a.Color.RED; //20
                }
                == a/Id.java
                package a;
                public class Id { //21
                private Id(int raw) {} //21
                public int getRaw() { throw null; } //21
                }
                == a/Wrapper.java
                package a;
                public class Wrapper { //23
                private Wrapper() {}
                public int plain() { throw null; } //23
                }
            "#]],
        );
    }

    #[test]
    fn delegation_and_an_unknown_supertype() {
        check(
            r#"package a
interface Source<T> { fun next(limit: Int): T; val done: Boolean }
class Wrapped(inner: Source<String>) : Source<String> by inner
class Odd : Missing()
"#,
            expect![[r#"
                == a/Source.java
                package a;
                public interface Source<T> { //2
                public abstract T next(int limit); //2
                public abstract boolean getDone(); //2
                }
                == a/Wrapped.java
                package a;
                public class Wrapped implements a.Source<java.lang.String> { //3
                public Wrapped(a.Source<java.lang.String> inner) {} //3
                public java.lang.String next(int p0) { throw null; } //3
                public boolean getDone() { throw null; } //3
                }
                == a/Odd.java
                package a;
                public class Odd extends semadex.unknown.Type { //4
                public Odd() {} //4
                }
            "#]],
        );
    }
}
