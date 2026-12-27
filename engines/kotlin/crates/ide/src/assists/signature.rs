//! semadex: other parameters for a function or a constructor, and for everything that calls it.

use hir::{
    FileId, ItemContainer, ItemId, ItemKind, ItemLocation, Modifiers, RootDatabase, SourceDatabase,
};
use syntax::{SyntaxNode, TextRange};

use super::java::{
    FromJava, JavaChange, JavaParameter, tell_java, type_from_java, type_in_java, value_in_java,
};
use super::{
    Change, Changes, Context, Offer, ancestors, is_name, names, not_in_java, overrides_unknown,
    replace,
};
use crate::diagnostics::TextEdit;
use crate::references::references;

/// One of the parameters that the declaration has.
#[derive(Clone)]
struct Parameter {
    name: String,
    /// With its modifiers, type and default value.
    text: String,
    range: TextRange,
    has_default: bool,
    vararg: bool,
    /// Which callers can't name.
    is_java: bool,
}

/// A parameter that it will have.
struct Wanted {
    /// Which of the old ones it is.
    old: Option<usize>,
    name: String,
    /// As declared: with a type, for a new one.
    text: String,
    /// What callers give for a new one.
    value: String,
}

pub(super) fn change(context: &Context<'_>) -> Option<Offer> {
    let name = context.target_name()?;
    let list = list_of(name)?;
    let old = parameters(context, list);
    let shown: Vec<&str> = old.iter().map(|p| p.name.as_str()).collect();
    let example = match shown.is_empty() {
        true => "count: Int = 1".to_owned(),
        false => shown.join(", "),
    };
    let title = "Change the parameters, as in `b, a, new: Type = value for the callers`";
    let title = if name.kind() == "type_identifier" {
        "Change the parameters of the constructor"
    } else {
        title
    };
    let change = match &context.name {
        // Shown with what is there; made when a new list was chosen.
        None => Ok(crate::references::SourceChange::default()),
        Some(wanted) if *wanted == example => Err(format!(
            "give the new parameters as the name, such as `{example}`"
        )),
        Some(wanted) => rewrite(context, name, list, &old, wanted),
    };
    Some(Offer::new("signature", title, "refactor.rewrite", change).named(&example))
}

/// The function of this name with one more parameter, last or before a last lambda.
pub(super) fn with_parameter(context: &Context<'_>, name: SyntaxNode<'_>, added: &str) -> Change {
    let list = list_of(name).ok_or("it isn't a function")?;
    let old = parameters(context, list);
    let mut all: Vec<&str> = old.iter().map(|p| p.name.as_str()).collect();
    let ends_with_lambda = old
        .last()
        .is_some_and(|p| p.vararg || p.text.contains("->"));
    all.insert(all.len() - usize::from(ends_with_lambda), added);
    rewrite(context, name, list, &old, &all.join(", "))
}

/// The parameter list of the function or class that is declared with this name.
fn list_of(name: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let declaration = name.parent()?;
    let kind = match declaration.kind() {
        "function_declaration" => "function_value_parameters",
        "class_declaration" => "primary_constructor",
        _ => return None,
    };
    syntax::named_children(declaration).find(|n| n.kind() == kind)
}

fn parameters(context: &Context<'_>, list: SyntaxNode<'_>) -> Vec<Parameter> {
    let mut out: Vec<Parameter> = Vec::new();
    // The modifiers of a parameter come before it, and its default value after it.
    let mut start = None;
    for node in syntax::named_children(list) {
        match node.kind() {
            "parameter_modifiers" => start = Some(node.start_byte()),
            "parameter" | "class_parameter" => {
                let first = start.take().unwrap_or(node.start_byte());
                let name = syntax::named_children(node).find(|n| is_name(*n));
                let before = &context.parse.text()[first..node.end_byte()];
                let is_class = node.kind() == "class_parameter";
                out.push(Parameter {
                    name: name.map_or("", |n| context.text(n)).to_owned(),
                    text: String::new(),
                    range: TextRange::new(first, node.end_byte()),
                    has_default: is_class && syntax::has_token(node, "="),
                    vararg: before.split_whitespace().any(|w| w == "vararg"),
                    is_java: false,
                });
            }
            kind if kind.ends_with("_comment") || kind.ends_with("modifiers") => {}
            _ => {
                if let Some(last) = out.last_mut() {
                    last.range.end = node.end_byte() as u32;
                    last.has_default = true;
                }
            }
        }
    }
    for p in &mut out {
        p.text = context.parse.text()[p.range.as_range()].to_owned();
    }
    out
}

/// `text` at the commas that are in no brackets or strings.
fn split(text: &str) -> Vec<&str> {
    let (mut out, mut depth, mut start, mut quoted) = (Vec::new(), 0, 0, false);
    let mut before = ' ';
    for (i, c) in text.char_indices() {
        match c {
            '"' if before != '\\' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' | '<' => depth += 1,
            '>' if before == '-' => {}
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 0 => {
                out.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        before = c;
    }
    out.push(text[start..].trim());
    out.retain(|part| !part.is_empty());
    out
}

/// The text without the brackets around it. `a: Int = f()` has none.
fn inside(text: &str) -> &str {
    text.strip_prefix('(')
        .and_then(|it| it.strip_suffix(')'))
        .unwrap_or(text)
}

fn wanted(old: &[Parameter], text: &str) -> Result<Vec<Wanted>, String> {
    let mut out: Vec<Wanted> = Vec::new();
    for part in split(inside(text.trim())) {
        let head = part.split([':', '=']).next().unwrap_or("").trim();
        let name = head.rsplit(' ').next().unwrap_or("").to_owned();
        if !syntax::names::is_plain_identifier(name.trim_matches('`')) {
            return Err(format!("`{part}` has no name that a parameter could have"));
        }
        if out.iter().any(|p| p.name == name) {
            return Err(format!("`{name}` is there twice"));
        }
        let index = old.iter().position(|p| p.name == name);
        let (text, value) = match index {
            Some(i) if part == name => (old[i].text.clone(), String::new()),
            Some(_) => (part.to_owned(), String::new()),
            None => {
                let (declared, value) = part.split_once('=').ok_or_else(|| {
                    format!("the callers need a value for the new `{name}`: `{name}: Type = value`")
                })?;
                if !declared.contains(':') {
                    return Err(format!(
                        "the new `{name}` needs a type: `{name}: Type = value`"
                    ));
                }
                (declared.trim().to_owned(), value.trim().to_owned())
            }
        };
        out.push(Wanted {
            old: index,
            name,
            text,
            value,
        });
    }
    Ok(out)
}

fn rewrite(
    context: &Context<'_>,
    name: SyntaxNode<'_>,
    list: SyntaxNode<'_>,
    old: &[Parameter],
    text: &str,
) -> Change {
    let wanted = wanted(old, text)?;
    let declaration = list.parent().ok_or("it isn't a function")?;
    let map = hir::file_item_source_map(context.db, context.source);
    let item = map.item_at(TextRange::of(declaration));
    let is_class = declaration.kind() == "class_declaration";
    if is_class {
        let body = syntax::named_children(declaration).find(|n| n.kind() == "class_body");
        if body.is_some_and(|b| {
            syntax::children_of_kind(b, "secondary_constructor")
                .next()
                .is_some()
        }) {
            return Err("the class has other constructors, which call this one".to_owned());
        }
        let is_data = item.is_some_and(|item| {
            let tree = hir::file_item_tree(context.db, context.source);
            tree.item(item).modifiers.contains(Modifiers::DATA)
        });
        let is_property = |text: &str| {
            let head = text.split(':').next().unwrap_or("");
            head.split_whitespace().any(|w| matches!(w, "val" | "var"))
        };
        if let Some(w) = wanted.iter().find(|w| is_data && !is_property(&w.text)) {
            return Err(format!(
                "a data class has only properties; write `val {}`",
                w.text
            ));
        }
        let kept: Vec<usize> = wanted.iter().filter_map(|w| w.old).collect();
        let appended = wanted
            .iter()
            .take(old.len())
            .enumerate()
            .all(|(i, w)| w.old == Some(i));
        if is_data && (!appended || kept.len() != old.len()) {
            return Err("code that takes the data class apart depends on the order; only new parameters at the end are safe".to_owned());
        }
    }
    if let Some(item) = item {
        let tree = hir::file_item_tree(context.db, context.source);
        let modifiers = tree.item(item).modifiers;
        if modifiers.contains(Modifiers::EXPECT) || modifiers.contains(Modifiers::ACTUAL) {
            return Err(
                "it is `expect` or `actual`, and has to change on each platform".to_owned(),
            );
        }
        let gone = |i: &usize| wanted.iter().all(|w| w.old != Some(*i));
        for property in (0..old.len()).filter(gone).filter_map(|i| {
            let map = hir::file_item_source_map(context.db, context.source);
            map.item_at(old[i].range)
        }) {
            let at = map.ranges(property).name_range.start as usize;
            let mut uses = references(context.db, context.file(), at, false);
            let own = TextRange::of(declaration);
            uses.retain(|used| used.file != context.file() || !own.contains_range(used.range));
            if !uses.is_empty() {
                let name = &tree.item(property).name;
                return Err(format!("`{name}` is used outside of the class"));
            }
            super::not_in_java(context, property)?;
        }
        let own = ItemLocation::in_file(context.source, item);
        let is_overridden = !is_class
            && hir::override_family(context.db, own).iter().any(|member| {
                let ItemContainer::File(file) = member.container else {
                    return false;
                };
                file.language(context.db) == hir::Language::Java
            });
        let head = &context.parse.text()[declaration.start_byte()..list.end_byte()];
        let has_overloads = super::has_word(head, "JvmOverloads");
        tell_java(
            context,
            item,
            in_java(old, &wanted, is_overridden, has_overloads),
        )?;
    }

    if item.is_none() && super::says_override(context, name) {
        return Err("change the declaration that it overrides, and it follows".to_owned());
    }

    if !is_class && let Some(line) = twin(context, declaration, name, &wanted) {
        return Err(format!(
            "line {line} has a `{}` with these parameters",
            context.text(name)
        ));
    }

    // A member is one with all it overrides and all that override it.
    let mut family: Vec<(FileId, ItemId)> = Vec::new();
    let mut local = Vec::new();
    let mut java = Vec::new();
    let mut functions = Vec::new();
    if let (Some(item), false) = (item, is_class) {
        overrides_unknown(context, item)?;
        let own = ItemLocation::in_file(context.source, item);
        let members = hir::override_family(context.db, own);
        let own_name = hir::file_item_tree(context.db, context.source)
            .item(item)
            .name;
        local = crate::references::local_overrides(context.db, &members, own_name.as_str());
        functions.clone_from(&members);
        for member in members {
            super::on_one_platform(context, member)?;
            match member.container {
                ItemContainer::File(file) if file.language(context.db) == hir::Language::Kotlin => {
                    family.push((file.file_id(context.db), member.item));
                }
                // The client changes it, and here is what Kotlin code calls.
                ItemContainer::File(file) if context.java.is_some() => {
                    let map = hir::file_item_source_map(context.db, file);
                    let name = map.ranges(member.item).name_range;
                    java.push((file.file_id(context.db), name));
                }
                _ => return Err("it overrides a member of a library or of Java".to_owned()),
            }
        }
    }
    let mut changes = Changes::new(context);
    let mut declared = java;
    let own = context.file();
    if family.is_empty() {
        redeclare(context, declaration, old, &wanted, own, &mut changes)?;
        declared.push((own, TextRange::of(name)));
    }
    let family = Family {
        members: family,
        local,
        declared,
        is_class,
        functions,
    };
    everywhere(changes, family, old, &wanted)
}

/// What gets other parameters together.
struct Family {
    members: Vec<(FileId, ItemId)>,
    /// The overriding functions of objects and local classes.
    local: Vec<crate::references::FileRange>,
    /// The names of what is changed already.
    declared: Vec<(FileId, TextRange)>,
    is_class: bool,
    /// All of them, for the lambdas that stand for one.
    functions: Vec<ItemLocation>,
}

/// Changes the declarations of a family and all that calls one of them.
fn everywhere(
    mut changes: Changes<'_>,
    family: Family,
    old: &[Parameter],
    wanted: &[Wanted],
) -> Change {
    let db = changes.db;
    let Family {
        members,
        local,
        mut declared,
        is_class,
        functions,
    } = family;
    for (file, item) in &members {
        let there = changes.context(*file)?;
        let ranges = hir::file_item_source_map(there.db, there.source).ranges(*item);
        let node = there.node_at(ranges.name_range).and_then(|n| n.parent());
        let node = node.ok_or("a function that overrides it isn't readable")?;
        redeclare(&there, node, old, wanted, *file, &mut changes)?;
        declared.push((*file, ranges.name_range));
    }
    for overriding in &local {
        let there = changes.context(overriding.file)?;
        let node = there.node_at(overriding.range).and_then(|n| n.parent());
        let node = node.ok_or("a function that overrides it isn't readable")?;
        redeclare(&there, node, old, wanted, overriding.file, &mut changes)?;
    }
    let mut calls = Vec::new();
    for (file, range) in declared {
        calls.extend(references(db, file, range.start as usize, false));
    }
    calls.sort();
    calls.dedup();
    let mut found = Vec::new();
    for used in calls {
        let source = db.source_file(used.file);
        if source.is_some_and(|source| source.language(db) == hir::Language::Java) {
            continue;
        }
        let there = changes.context(used.file)?;
        let node = there
            .node_at(used.range)
            .ok_or("a use of it wasn't found")?;
        if ancestors(node).any(|n| n.kind() == "import_header") {
            continue;
        }
        let line = there.parse.text()[..node.start_byte()]
            .matches('\n')
            .count()
            + 1;
        let is_declaration = node
            .parent()
            .is_some_and(|p| p.kind() == "function_declaration");
        if is_declaration {
            continue;
        }
        super::is_settled(&there, node)?;
        match arguments(node) {
            Some(call) => {
                found.push((TextRange::of(call), used, line));
            }
            // A class is also a type, and what its companion is reached by.
            None if is_class
                && node
                    .parent()
                    .is_none_or(|p| p.kind() != "callable_reference") => {}
            None => return Err(format!("the use in line {line} is no call")),
        }
    }
    // A call among the arguments of another is changed first, and is part of the other then.
    found.sort_by_key(|(call, ..)| call.end - call.start);
    let mut all: Vec<(FileId, TextEdit)> = Vec::new();
    for (file, range) in converted(db, &functions, &mut changes)? {
        let there = changes.context(file)?;
        let node = there.node_at(range).ok_or("a lambda isn't readable")?;
        let line = there.parse.text()[..node.start_byte()]
            .matches('\n')
            .count()
            + 1;
        let edit = taking(&there, node, old, wanted)
            .map_err(|why| format!("the function in line {line} {why}"))?;
        all.extend(edit.map(|edit| (file, edit)));
    }
    for (_, used, line) in found {
        let there = changes.context(used.file)?;
        let call = there.node_at(used.range).and_then(arguments);
        let call = call.ok_or("a use of it wasn't found")?;
        let inside = |edit: &TextEdit| TextRange::of(call).contains_range(edit.range);
        let (inner, others) = all
            .into_iter()
            .partition(|(file, edit)| *file == used.file && inside(edit));
        all = others;
        let inner: Vec<TextEdit> = inner.into_iter().map(|(_, edit)| edit).collect();
        let edit = pass(&there, call, old, wanted, &inner)
            .map_err(|why| format!("the call in line {line} {why}"))?;
        // What is outside of its brackets, as in `f(1) { f(2) }`.
        let kept = inner
            .into_iter()
            .filter(|it| !edit.range.contains_range(it.range));
        all.extend(kept.map(|it| (used.file, it)));
        all.push((used.file, edit));
    }
    all.into_iter()
        .for_each(|(file, edit)| changes.edit(file, edit));
    Ok(changes.finish())
}

/// Changes the Kotlin code that calls or overrides the method of Java whose name is at `offset`. Its
/// engine changes the Java code, and tells the parameters that it had and will have.
pub(crate) fn follow_java(
    db: &RootDatabase,
    file: FileId,
    offset: usize,
    old: &[(String, bool)],
    new: &[FromJava],
) -> Change {
    let declared = crate::references::declared_at(db, file, offset);
    let is_class = declared
        .iter()
        .any(|it| hir::item_tree(db, it.container).item(it.item).kind == ItemKind::Constructor);
    let mut family = Family {
        members: Vec::new(),
        local: Vec::new(),
        declared: Vec::new(),
        is_class,
        functions: Vec::new(),
    };
    let mut all: Vec<ItemLocation> = Vec::new();
    for one in declared {
        let members = match is_class {
            true => vec![one],
            false => hir::override_family(db, one),
        };
        all.extend(
            members
                .into_iter()
                .filter(|it| !all.contains(it))
                .collect::<Vec<_>>(),
        );
    }
    for member in &all {
        let ItemContainer::File(source) = member.container else {
            return Err("it overrides a member of a library".to_owned());
        };
        if source.language(db) == hir::Language::Kotlin {
            family.members.push((source.file_id(db), member.item));
        } else {
            let map = hir::file_item_source_map(db, source);
            let name = map.ranges(member.item).name_range;
            family.declared.push((source.file_id(db), name));
        }
    }
    if let (false, Some(one)) = (is_class, all.first()) {
        let name = hir::item_tree(db, one.container).item(one.item).name;
        family.local = crate::references::local_overrides(db, &all, name.as_str());
    }
    if !is_class {
        family.functions = all;
    }
    let old: Vec<Parameter> = old
        .iter()
        .map(|(name, vararg)| Parameter {
            name: name.clone(),
            text: String::new(),
            range: TextRange::new(0, 0),
            has_default: false,
            vararg: *vararg,
            is_java: true,
        })
        .collect();
    let is_overridden = !family.members.is_empty() || !family.local.is_empty();
    let mut wanted = Vec::new();
    for p in new {
        let mut text = String::new();
        if let Some(ty) = p.ty.as_deref().filter(|_| is_overridden) {
            let ty =
                type_from_java(ty).ok_or_else(|| format!("Kotlin has another word for `{ty}`"))?;
            text = format!("{}: {ty}", p.name);
        }
        let value = match (&p.value, p.old) {
            (Some(value), None) => value_in_java(value)
                .ok_or_else(|| format!("Kotlin may write `{value}` another way"))?,
            _ => String::new(),
        };
        wanted.push(Wanted {
            old: p.old,
            name: p.name.clone(),
            text,
            value,
        });
    }
    everywhere(Changes::of(db), family, &old, &wanted)
}

/// The line of another function beside `declaration` that has the name and takes the same types.
fn twin(
    context: &Context<'_>,
    declaration: SyntaxNode<'_>,
    name: SyntaxNode<'_>,
    wanted: &[Wanted],
) -> Option<usize> {
    let of = |text: &str| {
        let ty = text.split_once(':').map_or("", |(_, ty)| ty);
        let ty = ty.split('=').next().unwrap_or("");
        (text.contains("vararg "), ty.trim().to_owned())
    };
    let types: Vec<_> = wanted.iter().map(|w| of(&w.text)).collect();
    // What comes before the name, such as `String.`, tells them apart too.
    let receiver = |function: SyntaxNode<'_>, name: SyntaxNode<'_>| {
        let before = &context.parse.text()[function.start_byte()..name.start_byte()];
        let rest = before.rsplit_once("fun").map_or("", |(_, rest)| rest);
        rest.split_whitespace().collect::<String>()
    };
    let own = receiver(declaration, name);
    let beside = syntax::named_children(declaration.parent()?);
    let mut others = beside.filter(|n| *n != declaration && n.kind() == "function_declaration");
    let found = others.find(|other| {
        let other_name = syntax::named_children(*other).find(|n| is_name(*n));
        let list = other_name.and_then(list_of);
        let (Some(other_name), Some(list)) = (other_name, list) else {
            return false;
        };
        let parameters = parameters(context, list);
        context.text(other_name) == context.text(name)
            && receiver(*other, other_name) == own
            && parameters
                .iter()
                .map(|p| of(&p.text))
                .eq(types.iter().cloned())
    })?;
    let before = &context.parse.text()[..found.start_byte()];
    Some(before.matches('\n').count() + 1)
}

/// What Java code needs with these parameters.
fn in_java(
    old: &[Parameter],
    wanted: &[Wanted],
    is_overridden: bool,
    has_overloads: bool,
) -> JavaChange {
    let is_last = |text: &str, is_last: bool| is_last || !text.contains("vararg ");
    let ends = old
        .iter()
        .zip(1..)
        .all(|(p, n)| is_last(&p.text, n == old.len()))
        && wanted
            .iter()
            .zip(1..)
            .all(|(p, n)| is_last(&p.text, n == wanted.len()));
    if !ends {
        return JavaChange::Refused("in Java only the last parameter can be a `vararg`".to_owned());
    }
    let mut new = Vec::new();
    for w in wanted {
        let is_same = w.old.is_some_and(|i| old[i].text == w.text);
        let mut declared = None;
        if !is_same {
            let ty = w.text.split_once(':').map_or("", |(_, ty)| ty);
            let ty = ty.split('=').next().unwrap_or("");
            let Some(ty) = type_in_java(ty) else {
                return JavaChange::Refused(format!("Java has another word for `{}`", ty.trim()));
            };
            let mut text = format!("{ty} {}", w.name);
            if w.old.is_none() {
                let Some(value) = value_in_java(&w.value) else {
                    let why = format!("Java may write `{}` another way", w.value);
                    return JavaChange::Refused(why);
                };
                text.push_str(&format!(" = {value}"));
            }
            declared = Some(text);
        }
        new.push(JavaParameter {
            name: w.name.clone(),
            declared,
        });
    }
    JavaChange::Parameters {
        old: old.iter().map(|p| p.name.clone()).collect(),
        new,
        is_overridden,
        has_overloads,
    }
}

/// The list of one declaration. A function that overrides can have other names for the same.
fn redeclare(
    context: &Context<'_>,
    declaration: SyntaxNode<'_>,
    old: &[Parameter],
    wanted: &[Wanted],
    file: FileId,
    changes: &mut Changes<'_>,
) -> Result<(), String> {
    let kinds = ["function_value_parameters", "primary_constructor"];
    let list = syntax::named_children(declaration).find(|n| kinds.contains(&n.kind()));
    let list = list.ok_or("its parameters aren't readable")?;
    let own = parameters(context, list);
    if own.len() != old.len() {
        return Err("a function that overrides it has other parameters".to_owned());
    }
    for (i, gone) in own
        .iter()
        .enumerate()
        .filter(|(i, _)| wanted.iter().all(|w| w.old != Some(*i)))
    {
        let used = names(declaration).any(|n| {
            !gone.range.contains_range(TextRange::of(n))
                && context.text(n) == gone.name
                && super::is_unqualified(n)
        });
        if used {
            return Err(format!(
                "`{}` is used in the code of the function",
                own[i].name
            ));
        }
    }
    let texts: Vec<String> = wanted
        .iter()
        .map(|w| match w.old {
            Some(i) if w.text == old[i].text => own[i].text.clone(),
            Some(i) if w.name == old[i].name && own[i].name != w.name => {
                let (_, ty) = w.text.split_once(':').unwrap_or(("", &w.text));
                format!("{}:{ty}", own[i].name)
            }
            // Its default value stays where the base function has it.
            _ => w.text.clone(),
        })
        .collect();
    let open = syntax::token(list, "(").ok_or("its parameters aren't readable")?;
    let close = syntax::token(list, ")").ok_or("its parameters aren't readable")?;
    let inside = &context.parse.text()[open.end_byte()..close.start_byte()];
    let new_text = laid_out(inside, &texts, context.indent(declaration.start_byte()));
    let range = TextRange::new(open.end_byte(), close.start_byte());
    changes.edit(file, TextEdit { range, new_text });
    Ok(())
}

/// One in each line if that is how it was.
fn laid_out(before: &str, parts: &[String], indent: &str) -> String {
    if parts.is_empty() || !before.trim_end_matches([' ', '\t']).ends_with('\n') {
        return parts.join(", ");
    }
    let comma = if before.trim_end().ends_with(',') {
        ","
    } else {
        ""
    };
    let inner = format!("\n{indent}    ");
    format!(
        "{inner}{}{comma}\n{indent}",
        parts.join(&format!(",{inner}"))
    )
}

/// What holds the arguments of the call that this name is the function of.
fn arguments(name: SyntaxNode<'_>) -> Option<SyntaxNode<'_>> {
    let parent = name.parent()?;
    if parent.kind() == "user_type" {
        let call = parent
            .parent()
            .filter(|p| p.kind() == "constructor_invocation")?;
        return Some(call);
    }
    let callee = match parent.kind() {
        "navigation_suffix" => parent.parent()?,
        _ => name,
    };
    let call = callee.parent().filter(|p| p.kind() == "call_expression")?;
    let is_callee = syntax::named_children(call).next() == Some(callee);
    is_callee
        .then(|| syntax::named_children(call).last())
        .flatten()
}

fn does_something(context: &Context<'_>, argument: SyntaxNode<'_>) -> bool {
    !is_fixed(argument) && syntax::descendants(argument).any(|n| super::inline::acts(context, n))
}

/// Whether an argument is the same whenever it's computed.
fn is_fixed(argument: SyntaxNode<'_>) -> bool {
    let value = syntax::named_children(argument).last();
    value.is_none_or(|value| {
        let is_text = value.kind() == "string_literal"
            && syntax::descendants(value).all(|n| !n.kind().starts_with("interpolated"));
        is_text
            || (value.kind().ends_with("_literal")
                && !matches!(
                    value.kind(),
                    "string_literal" | "object_literal" | "collection_literal"
                ))
            || matches!(value.kind(), "this_expression" | "anonymous_function")
    })
}

/// The arguments by their names, as another order would have the code run in another order.
fn in_the_same_order(
    context: &Context<'_>,
    call: SyntaxNode<'_>,
    old: &[Parameter],
    wanted: &[Wanted],
    given: &[Vec<(bool, String)>],
    computed: &[(usize, SyntaxNode<'_>)],
    stays: bool,
) -> Result<TextEdit, String> {
    let list = syntax::named_children(call).find(|n| n.kind() == "value_arguments");
    let has_lambda = given.last().is_some_and(|all| !all.is_empty())
        && computed.iter().all(|(i, _)| i + 1 != old.len());
    let list = list.filter(|_| !has_lambda && old.iter().all(|p| !p.vararg && !p.is_java));
    let list = list.ok_or("would compute its arguments in another order")?;
    let mut parts = Vec::new();
    for (i, _) in computed {
        let kept = wanted.iter().find(|w| w.old == Some(*i));
        if let (Some(kept), Some((is_named, text))) = (kept, given[*i].first()) {
            parts.push(match is_named {
                true => text.clone(),
                false => format!("{} = {text}", kept.name),
            });
        }
    }
    let new = wanted.iter().filter(|w| w.old.is_none());
    // The lambda after the brackets is the last one anyway.
    debug_assert!(stays || !has_lambda);
    parts.extend(new.map(|w| format!("{} = {}", w.name, w.value)));
    let before = inside(context.text(list));
    let indent = context.indent(call.start_byte());
    let new_text = format!("({})", laid_out(before, &parts, indent));
    Ok(TextEdit {
        range: TextRange::of(list),
        new_text,
    })
}

/// The lambdas, and other values, that are an object of an interface with one of these functions.
fn converted(
    db: &RootDatabase,
    functions: &[ItemLocation],
    changes: &mut Changes<'_>,
) -> Result<Vec<(FileId, TextRange)>, String> {
    let mut interfaces: Vec<ItemLocation> = Vec::new();
    for function in functions {
        let ItemContainer::File(source) = function.container else {
            continue;
        };
        let types = hir::Types::new(db, source);
        let tree = hir::item_tree(db, function.container);
        let Some(class) = tree.item(function.item).parent else {
            continue;
        };
        let class = ItemLocation {
            container: function.container,
            item: class,
        };
        let below = hir::implementations(db, class);
        let mut own = std::iter::once(class).chain(below);
        if let Some(found) = own.find(|class| types.functional_method(*class) == Some(*function)) {
            interfaces.push(class);
            if found != class {
                interfaces.push(found);
            }
            interfaces
                .extend(own.filter(|class| types.functional_method(*class) == Some(*function)));
        }
    }
    let mut out = Vec::new();
    if interfaces.is_empty() {
        return Ok(out);
    }
    for source in db.all_files() {
        let sees = source.language(db) == hir::Language::Kotlin
            && interfaces.iter().any(|class| hir::sees(db, source, *class));
        if sees {
            let found = hir::infer_file(db, source).converted_functions();
            let found = found.into_iter().filter(|(_, it)| functions.contains(it));
            out.extend(found.map(|(range, _)| (source.file_id(db), range)));
        }
    }
    // `Sender { a, b -> … }` calls the interface.
    for class in interfaces {
        let ItemContainer::File(source) = class.container else {
            continue;
        };
        let map = hir::file_item_source_map(db, source);
        let name = map.ranges(class.item).name_range.start as usize;
        for used in references(db, source.file_id(db), name, false) {
            let source = db.source_file(used.file);
            if source.is_none_or(|source| source.language(db) == hir::Language::Java) {
                continue;
            }
            let there = changes.context(used.file)?;
            let Some(call) = there.node_at(used.range).and_then(arguments) else {
                continue;
            };
            let in_brackets = syntax::named_children(call)
                .filter(|n| n.kind() == "value_arguments")
                .flat_map(syntax::named_children)
                .filter_map(|argument| syntax::named_children(argument).last());
            let after = syntax::named_children(call)
                .filter(|n| n.kind() == "annotated_lambda")
                .filter_map(|n| syntax::named_children(n).find(|n| n.kind() == "lambda_literal"));
            let given = in_brackets.chain(after);
            out.extend(given.map(|value| (used.file, TextRange::of(value))));
        }
    }
    out.sort_by_key(|(file, range)| (*file, range.start, range.end));
    out.dedup();
    Ok(out)
}

/// Gives a lambda the wanted parameters. A new one isn't used in it, so it needs no name.
fn taking(
    context: &Context<'_>,
    node: SyntaxNode<'_>,
    old: &[Parameter],
    wanted: &[Wanted],
) -> Result<Option<TextEdit>, String> {
    let is_same =
        wanted.len() == old.len() && wanted.iter().enumerate().all(|(i, w)| w.old == Some(i));
    if is_same {
        return Ok(None);
    }
    if node.kind() != "lambda_literal" {
        return Err("is no lambda, and has other parameters".to_owned());
    }
    let head = syntax::named_children(node).find(|n| n.kind() == "lambda_parameters");
    let arrow = syntax::token(node, "->");
    let own: Vec<SyntaxNode<'_>> = head
        .into_iter()
        .flat_map(syntax::named_children)
        .filter(|n| !n.kind().ends_with("_comment"))
        .collect();
    let is_used = |parameter: Option<SyntaxNode<'_>>| {
        let inside =
            |n| parameter.is_some_and(|p| TextRange::of(p).contains_range(TextRange::of(n)));
        let declared: Vec<&str> = match parameter {
            Some(parameter) => names(parameter).map(|n| context.text(n)).collect(),
            None => vec!["it"],
        };
        let mut used = names(node).filter(|n| !inside(*n));
        used.any(|n| declared.contains(&context.text(n)) && super::is_unqualified(n))
    };
    let has_it = arrow.is_none() && old.len() == 1 && is_used(None);
    if own.len() != old.len() && (arrow.is_some() || old.len() > 1) {
        return Err("has other parameters".to_owned());
    }
    for i in (0..old.len()).filter(|i| wanted.iter().all(|w| w.old != Some(*i))) {
        let parameter = own.get(i).copied();
        if has_it || parameter.is_some_and(|p| is_used(Some(p))) {
            return Err(format!(
                "uses `{}`",
                parameter.map_or("it", |p| context.text(p))
            ));
        }
    }
    let texts: Vec<&str> = wanted
        .iter()
        .map(|w| match w.old {
            Some(i) if has_it => ["it"][i],
            Some(i) => own.get(i).map_or("_", |p| context.text(*p)),
            None => "_",
        })
        .collect();
    let open = node.start_byte() + 1;
    let end = arrow.map_or(open, |arrow| arrow.end_byte());
    // One that isn't used needs no mention, unless `it` is one of an outer lambda.
    let needs_none = arrow.is_none() && texts.len() < 2 && (has_it || !is_used(None));
    let mut new_text = match texts.is_empty() || needs_none {
        true => String::new(),
        false => format!(" {} ->", texts.join(", ")),
    };
    let rest = &context.parse.text()[end..];
    if !new_text.is_empty() && !rest.starts_with(char::is_whitespace) {
        new_text.push(' ');
    }
    let range = TextRange::new(open, end);
    Ok(Some(TextEdit { range, new_text }))
}

/// The code of a node with the changes that are made in it.
fn with_edits(context: &Context<'_>, node: SyntaxNode<'_>, edits: &[TextEdit]) -> String {
    let mut inside: Vec<&TextEdit> = edits
        .iter()
        .filter(|edit| TextRange::of(node).contains_range(edit.range))
        .collect();
    inside.sort_by_key(|edit| edit.range.start);
    let mut text = context.text(node).to_owned();
    for edit in inside.into_iter().rev() {
        let start = edit.range.start as usize - node.start_byte();
        let end = edit.range.end as usize - node.start_byte();
        text.replace_range(start..end, &edit.new_text);
    }
    text
}

fn pass(
    context: &Context<'_>,
    call: SyntaxNode<'_>,
    old: &[Parameter],
    wanted: &[Wanted],
    changed: &[TextEdit],
) -> Result<TextEdit, String> {
    let list = syntax::named_children(call).find(|n| n.kind() == "value_arguments");
    let lambda = syntax::named_children(call).find(|n| n.kind() == "annotated_lambda");
    let mut given: Vec<Vec<(bool, String)>> = vec![Vec::new(); old.len()];
    // The arguments in the order in which they are computed.
    let mut computed: Vec<(usize, SyntaxNode<'_>)> = Vec::new();
    let mut position = 0;
    let all = list
        .into_iter()
        .flat_map(|l| syntax::children_of_kind(l, "value_argument"));
    for argument in all {
        let text = with_edits(context, argument, changed);
        let first = syntax::named_children(argument).next();
        let is_named = syntax::has_token(argument, "=");
        let index = match (is_named, first) {
            (true, Some(first)) => {
                let name = context.text(first);
                old.iter().position(|p| p.name == name)
            }
            _ => {
                let index = position;
                if old.get(position).is_some_and(|p| !p.vararg) {
                    position += 1;
                }
                Some(index)
            }
        };
        let slot = index
            .and_then(|i| given.get_mut(i))
            .ok_or("has other arguments")?;
        slot.push((is_named, text));
        computed.extend(index.map(|index| (index, argument)));
    }
    let last = old.len().checked_sub(1);
    let stays = lambda.is_some() && wanted.last().is_some_and(|w| w.old == last);
    if let (Some(lambda), false) = (lambda, stays) {
        let slot = last
            .and_then(|i| given.get_mut(i))
            .ok_or("has other arguments")?;
        slot.push((false, with_edits(context, lambda, changed)));
    }
    let place = |i: usize| wanted.iter().position(|w| w.old == Some(i));
    let is_reordered = computed.iter().enumerate().any(|(at, (i, first))| {
        computed[at + 1..].iter().any(|(j, second)| {
            let swapped = matches!((place(*i), place(*j)), (Some(i), Some(j)) if j < i);
            swapped
                && (does_something(context, *first) && !is_fixed(*second)
                    || does_something(context, *second) && !is_fixed(*first))
        })
    });
    if is_reordered {
        return in_the_same_order(context, call, old, wanted, &given, &computed, stays);
    }
    let mut parts: Vec<String> = Vec::new();
    // After one that is left out, the others need their names.
    let mut by_name = false;
    for w in wanted {
        let Some(i) = w.old else {
            parts.push(if by_name {
                format!("{} = {}", w.name, w.value)
            } else {
                w.value.clone()
            });
            continue;
        };
        if given[i].is_empty() {
            by_name = true;
            continue;
        }
        for (is_named, text) in &given[i] {
            by_name |= *is_named && !old[i].vararg;
            match by_name && !is_named {
                true if old[i].vararg => {
                    return Err("has several arguments for one parameter".to_owned());
                }
                true => parts.push(format!("{} = {text}", w.name)),
                false => parts.push(text.clone()),
            }
        }
        // It would take what follows too.
        by_name |= old[i].vararg;
    }
    let end = lambda.filter(|_| !stays).map_or(0, |l| l.end_byte());
    let (range, before) = match list {
        Some(list) => (
            TextRange::new(list.start_byte(), list.end_byte().max(end)),
            inside(context.text(list)),
        ),
        None => (TextRange::new(call.start_byte(), call.start_byte()), ""),
    };
    let lambda_only = list.is_none() && lambda.is_some();
    if lambda_only && !stays {
        // The braces become an argument.
        return Ok(replace(call, format!("({})", parts.join(", "))));
    }
    let new_text = match parts.is_empty() && lambda_only {
        true => String::new(),
        false => format!(
            "({})",
            laid_out(before, &parts, context.indent(call.start_byte()))
        ),
    };
    Ok(TextEdit { range, new_text })
}

/// Deletes what nothing uses.
pub(super) fn delete(context: &Context<'_>) -> Option<Offer> {
    let name = context.target_name()?;
    let mut declaration = name.parent()?;
    if declaration.kind() == "variable_declaration" {
        declaration = declaration.parent()?;
    }
    if !declaration.kind().ends_with("_declaration") && declaration.kind() != "type_alias" {
        return None;
    }
    let change = || {
        let own = super::whole_range(declaration);
        let mut uses = references(context.db, context.file(), name.start_byte(), false);
        uses.retain(|u| u.file != context.file() || !own.contains_range(u.range));
        let is_outermost = declaration
            .parent()
            .is_some_and(|p| p.kind() == "source_file");
        if is_outermost
            && declaration.kind() == "function_declaration"
            && context.text(name) == "main"
        {
            return Err("the program starts there".to_owned());
        }
        let map = hir::file_item_source_map(context.db, context.source);
        let item = map.item_at(TextRange::of(declaration));
        if item.is_none() && super::says_override(context, name) {
            return Err("it overrides another".to_owned());
        }
        if let Some(item) = item {
            not_in_java(context, item)?;
            overrides_unknown(context, item)?;
            let location = ItemLocation::in_file(context.source, item);
            let tree = hir::file_item_tree(context.db, context.source);
            let is_class = matches!(tree.item(item).kind, ItemKind::Class(_));
            if !is_class && super::is_overridden(context, location) {
                return Err("others override it, or it overrides another".to_owned());
            }
        }
        if !uses.is_empty() {
            let mut files: Vec<FileId> = uses.iter().map(|u| u.file).collect();
            files.dedup();
            return Err(format!(
                "it is used {} times in {} files; `refs` lists them",
                uses.len(),
                files.len()
            ));
        }
        Ok(context.change(vec![super::inline::removed(context, declaration)]))
    };
    Some(Offer::new(
        "delete",
        "Delete, as nothing uses it",
        "refactor.rewrite",
        change(),
    ))
}
