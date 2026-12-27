//! semadex: Java code that uses what a refactoring of Kotlin code changes.
//!
//! This engine changes only Kotlin code. A client that has an engine for Java too, which reads
//! the Kotlin declarations as Java (see `java_stubs`), is told what to ask that one for.

use std::cell::RefCell;
use std::rc::Rc;

use hir::{FileId, Language};
use syntax::TextRange;

use super::{Context, has_word};

/// What has to happen in Java code for a change to be complete.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InJava {
    /// The Kotlin declaration, by its name.
    pub file: FileId,
    pub name: TextRange,
    /// Those that it overrides or that override it, which are changed together: Java code can use
    /// any of them.
    pub family: Vec<(FileId, TextRange)>,
    pub change: JavaChange,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum JavaChange {
    /// None, so Java code must not use it; with why.
    Refused(String),
    /// Other parameters. Those that are left out of `old` are only seen from Java.
    Parameters {
        old: Vec<String>,
        new: Vec<JavaParameter>,
        /// Java declarations are part of what it overrides or is overridden by.
        is_overridden: bool,
        /// There is one for each parameter that can be left out (`@JvmOverloads`).
        has_overloads: bool,
    },
    /// The opposite meaning, and this name.
    Invert { from: String, to: String },
    /// Another class for a function or property of a file: `a.UtilsKt`.
    Facade(String),
    /// Another package for a class.
    Package(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct JavaParameter {
    pub name: String,
    /// `int count = 1`, for a new one; `long count` for one with another type.
    pub declared: Option<String>,
}

/// A parameter that a method of Java gets, of which Kotlin code has to know.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FromJava {
    pub name: String,
    /// Which of the old ones it is.
    pub old: Option<usize>,
    /// The type as Java writes it, where it is new or another one.
    pub ty: Option<String>,
    /// What callers pass for a new one.
    pub value: Option<String>,
}

/// Where a refactoring says what Java code needs, if the client takes care of that.
pub(super) type Sink = Rc<RefCell<Vec<InJava>>>;

/// Leaves what Java needs of a declaration to the client. Without one that can, fails when Java
/// code may use the declaration.
pub(super) fn tell_java(
    context: &Context<'_>,
    item: hir::ItemId,
    change: JavaChange,
) -> Result<(), String> {
    let tree = hir::file_item_tree(context.db, context.source);
    let own = hir::ItemLocation::in_file(context.source, item);
    let members = match tree.item(item).kind {
        hir::ItemKind::Class(_) => vec![own],
        _ => hir::override_family(context.db, own),
    };
    let mut above = (members.len() == 1).then_some(item);
    while let Some(id) = above {
        if tree.item(id).visibility == hir::Visibility::Private {
            return Ok(());
        }
        above = tree.item(id).parent;
    }
    if let Some(sink) = &context.java {
        let map = hir::file_item_source_map(context.db, context.source);
        let name = map.ranges(item).name_range;
        let place = |member: &hir::ItemLocation| {
            let hir::ItemContainer::File(file) = member.container else {
                return None;
            };
            if file.language(context.db) != Language::Kotlin {
                return None;
            }
            let map = hir::file_item_source_map(context.db, file);
            let place = (file.file_id(context.db), map.ranges(member.item).name_range);
            (place != (context.file(), name)).then_some(place)
        };
        sink.borrow_mut().push(InJava {
            file: context.file(),
            name,
            family: members.iter().filter_map(place).collect(),
            change,
        });
        return Ok(());
    }
    let name = tree.item(item).name.to_string();
    let mut words = vec![name.clone()];
    if let hir::ItemKind::Property { .. } = tree.item(item).kind {
        let mut rest = name.chars();
        let first = rest.next().map(|c| c.to_ascii_uppercase());
        let capital: String = first.into_iter().chain(rest).collect();
        words.extend(["get", "set"].map(|start| format!("{start}{capital}")));
    }
    let package = tree.package.to_string();
    let uses = |file: hir::SourceFile| {
        let text = file.text(context.db);
        file.language(context.db) == Language::Java
            && words.iter().any(|word| has_word(text, word))
            && (text.contains(&package)
                || hir::file_item_tree(context.db, file).package == tree.package)
    };
    match context.db.all_files().into_iter().any(uses) {
        true => Err(format!("Java code may use `{name}`, and isn't changed")),
        false => Ok(()),
    }
}

/// Fails when Java code uses the declaration, as it can't be changed with it.
pub(super) fn not_in_java(context: &Context<'_>, item: hir::ItemId) -> Result<(), String> {
    let why = "it can't be changed along".to_owned();
    tell_java(context, item, JavaChange::Refused(why))
}

/// A type of Kotlin as Java writes it. `None` for one whose class isn't in every Java file.
pub(super) fn type_in_java(written: &str) -> Option<String> {
    let written = written.trim();
    let (name, nullable) = match written.strip_suffix('?') {
        Some(name) => (name.trim(), true),
        None => (written, false),
    };
    let name = name.strip_prefix("kotlin.").unwrap_or(name);
    let (plain, boxed) = match name {
        "Int" => ("int", "Integer"),
        "Long" => ("long", "Long"),
        "Short" => ("short", "Short"),
        "Byte" => ("byte", "Byte"),
        "Char" => ("char", "Character"),
        "Boolean" => ("boolean", "Boolean"),
        "Float" => ("float", "Float"),
        "Double" => ("double", "Double"),
        "String" => ("String", "String"),
        "Any" => ("Object", "Object"),
        _ => {
            let is_qualified = name.contains('.')
                && name.split('.').all(syntax::names::is_plain_identifier)
                && !name.starts_with("collections.");
            return is_qualified.then(|| name.to_owned());
        }
    };
    Some(if nullable { boxed } else { plain }.to_owned())
}

/// A type of Java as Kotlin writes it. `None` for one that may need more than a word.
pub(super) fn type_from_java(written: &str) -> Option<String> {
    let written = written.trim();
    let name = written.strip_prefix("java.lang.").unwrap_or(written);
    Some(match name {
        "int" => "Int".to_owned(),
        "long" => "Long".to_owned(),
        "short" => "Short".to_owned(),
        "byte" => "Byte".to_owned(),
        "char" => "Char".to_owned(),
        "boolean" => "Boolean".to_owned(),
        "float" => "Float".to_owned(),
        "double" => "Double".to_owned(),
        "Integer" => "Int?".to_owned(),
        "Character" => "Char?".to_owned(),
        "Long" | "Short" | "Byte" | "Boolean" | "Float" | "Double" | "String" => format!("{name}?"),
        "Object" => "Any?".to_owned(),
        _ => {
            let is_qualified =
                name.contains('.') && name.split('.').all(syntax::names::is_plain_identifier);
            return is_qualified.then(|| format!("{name}?"));
        }
    })
}

/// A value of Kotlin as Java writes it, when both write it the same way.
pub(super) fn value_in_java(written: &str) -> Option<String> {
    let written = written.trim();
    let is_number = |text: &str| {
        let digits = text
            .strip_suffix(['L', 'f', 'F'])
            .unwrap_or(text)
            .strip_prefix('-')
            .unwrap_or(text.strip_suffix(['L', 'f', 'F']).unwrap_or(text));
        digits.starts_with(|c: char| c.is_ascii_digit())
            && digits.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '_'))
            && !digits.ends_with(['.', '_'])
            // What starts with 0 is octal there.
            && (digits == "0" || !digits.starts_with('0') || digits.starts_with("0."))
    };
    let inside = |quote: char| {
        let text = written.strip_prefix(quote)?.strip_suffix(quote)?;
        let mut escaped = false;
        for c in text.chars() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                // A template, or the end of one text and the start of another.
                '$' | '\n' => return None,
                c if c == quote => return None,
                _ => {}
            }
        }
        (!escaped && !text.contains("\\$")).then_some(text)
    };
    let same = matches!(written, "true" | "false" | "null")
        || is_number(written)
        || inside('"').is_some()
        || inside('\'').is_some_and(|text| !text.is_empty());
    same.then(|| written.to_owned())
}
