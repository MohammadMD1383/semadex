//! Conversions inside one file: write out a return type, braces of arrow functions, template
//! strings, and `import * as a` to and from `import { b }`. After TypeScript 6
//! (`services/refactors/`), with more refusals.

use super::extract::{import_edit, shorten, type_text, unique};
use super::fixes::at;
use super::project::{function_of, name_at};
use super::scope;
use super::{Edit, File, Refactoring, Refusal, is_identifier};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node, SymbolFlags};
use tsrs_core::P;

pub fn offered(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Vec<Refactoring> {
    let mut out = Vec::new();
    let mut add = |title: &str, kind, id: &str, new_name: Option<String>, outcome| out.push(Refactoring { title: title.into(), kind, id: id.into(), new_name, outcome });
    if let Some(function) = function_at(f, range) {
        let has_type = function.type_node().is_some() || f.js || function.body().is_none();
        if !has_type && !matches!(function.kind(), Kind::Constructor | Kind::SetAccessor) {
            add("Write out the return type", "refactor.rewrite.function.returnType", "return-type", None, return_type(f, function));
        }
        if function.kind() == Kind::ArrowFunction {
            match function.body() {
                Some(b) if b.kind() == Kind::Block => {
                    if let [s] = b.statements() && s.kind() == Kind::ReturnStatement && s.expression().is_some() {
                        add("Remove braces from arrow function", "refactor.rewrite.arrow.braces.remove", "braces", None, without_braces(f, b, *s));
                    }
                }
                Some(b) => add("Add braces to arrow function", "refactor.rewrite.arrow.braces.add", "braces", None, Ok(with_braces(f, function, b))),
                None => {}
            }
        }
    }
    let n = at(f, range);
    if let Some(sum) = n.and_then(sum) {
        add("Convert to template string", "refactor.rewrite.string", "template", None, template(f, sum));
    }
    let import = n.and_then(|n| ast::find_ancestor(n, |n| n.kind() == Kind::ImportDeclaration));
    let bindings = import.and_then(|i| i.import_clause()).and_then(|c| c.as_import_clause().named_bindings);
    match bindings {
        Some(b) if b.kind() == Kind::NamespaceImport => add("Convert namespace import to named imports", "refactor.rewrite.import.named", "import-names", None, named(f, b)),
        Some(b) if b.kind() == Kind::NamedImports && !b.elements().is_empty() => {
            let module = import.expect("it has bindings").as_import_declaration().module_specifier.text();
            let default = unique(f, &module_name(module), b);
            let name = name.unwrap_or(&default).to_owned();
            let outcome = namespace(f, b, &name);
            add("Convert named imports to namespace import", "refactor.rewrite.import.namespace", "import-all", Some(name), outcome);
        }
        _ => {}
    }
    out
}

/// The function whose name or head, before its body, is at a place, or that is the whole range.
fn function_at(f: &mut File, range: &Range<usize>) -> Option<P<Node>> {
    if let Some(function) = name_at(f, range).and_then(function_of) {
        return Some(function);
    }
    let n = at(f, range)?;
    let function = ast::find_ancestor(n, |n| ast::is_function_like(n) && n.body().is_some())?;
    let whole = !range.is_empty() && f.start(function) == range.start && f.end(function) == range.end;
    let arrow = function.kind() == Kind::ArrowFunction && {
        let token = arrow(f, function);
        token.start <= range.start && range.end <= token.end
    };
    (whole || arrow).then_some(function)
}

/// Where the `=>` is.
fn arrow(f: &File, function: P<Node>) -> Range<usize> {
    function.as_arrow_function().equals_greater_than_token.map_or(0..0, |t| f.start(t)..f.end(t))
}

// Return types

fn return_type(f: &mut File, function: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let signature = f.checker.get_signature_from_declaration_exported(function);
    let mut imports = Vec::new();
    let predicate = f.checker.get_type_predicate_of_signature_exported(signature);
    let t = match predicate {
        Some(p) => p.type_(),
        None => Some(f.checker.get_return_type_of_signature_exported(signature)),
    };
    let mut text = String::new();
    if let Some(t) = t {
        // Read from around it, because its own node also sees what is declared in its body. Its
        // type parameters are then `needed`, and there.
        let outside = function.parent().unwrap_or(function);
        let (whole, _) = type_text(f, t, outside, function).ok_or("the type has a name that can't be used there")?;
        text = shorten(f, whole, function, &mut imports);
    }
    if let Some(p) = predicate {
        // `asserts value is `, without the type.
        let all = f.checker.type_predicate_to_string_exported(p);
        let head = if t.is_some() { all.find(" is ").map_or(&*all, |i| &all[..i + 4]) } else { &all };
        text.insert_str(0, head);
    }
    if text.contains("unique symbol") {
        return Err("the type is that of one certain symbol, which can't be written here".into());
    }
    if text.contains("import(") {
        return Err("the type has a name that is taken here, or that its module does not export".into());
    }
    let mut edits = Vec::new();
    if function.kind() == Kind::ArrowFunction {
        let arrow = arrow(f, function).start;
        let end = f.text[..arrow].trim_end().len();
        // `a => a` has nothing to put a type behind.
        if let [p] = function.parameters() && f.end(*p) == end && !f.text[..end].ends_with(')') {
            edits.push(Edit { at: f.start(*p)..f.start(*p), text: "(".into() });
            edits.push(Edit { at: end..end, text: format!("): {text}") });
        } else {
            edits.push(Edit { at: end..end, text: format!(": {text}") });
        }
        // `=> { a: 1 }` can't be mistaken, but a function type before `=>` needs its own brackets.
        if text.contains("=>") {
            let last = edits.last_mut().expect("just added");
            last.text = last.text.replacen(&text, &format!("({text})"), 1);
        }
    } else {
        let body = f.start(function.body().ok_or("it has no body here")?);
        let from = function.parameters().last().map_or_else(|| function.name().map_or(f.start(function), |n| f.end(n)), |p| f.end(*p));
        let at = closing(&f.text[from..body]).ok_or("its parameters have no end")?;
        edits.push(Edit { at: from + at..from + at, text: format!(": {text}") });
    }
    edits.extend(import_edit(f, &imports));
    Ok(edits)
}

/// The offset after the last `)`, comments aside.
pub fn closing(code: &str) -> Option<usize> {
    let (mut at, mut found) = (0, None);
    while let Some(c) = code[at..].chars().next() {
        let skip = if code[at..].starts_with("//") { Some(code[at..].find('\n').unwrap_or(code.len() - at)) } else if code[at..].starts_with("/*") { code[at..].find("*/").map(|i| i + 2) } else { None };
        at += skip.unwrap_or(c.len_utf8());
        if skip.is_none() && c == ')' {
            found = Some(at);
        }
    }
    found
}

// Braces

fn with_braces(f: &File, function: P<Node>, body: P<Node>) -> Vec<Edit> {
    let indent = f.indent(arrow(f, function).start);
    let value = ast::skip_parentheses(body);
    // `=> ({ a: 1 })` needs its brackets only without `return`. Comments in them stay.
    let bare = value.kind() == Kind::ObjectLiteralExpression && f.slice(body).len() == f.slice(value).len() + 2;
    let n = if bare { value } else { body };
    let from = arrow(f, function).end;
    let same_line = f.text[from..f.start(body)].trim_matches([' ', '\t']).is_empty();
    let inner = format!("{indent}{}", f.unit);
    let code = if same_line { f.moved(&[n], f.start(n)..f.end(n), &inner) } else { f.slice(n).to_owned() };
    if same_line {
        return vec![Edit { at: f.start(body)..f.end(body), text: format!("{{\n{inner}return {code}{}\n{indent}}}", f.semi) }];
    }
    // The body has lines of its own already, maybe with comments before it.
    let between = &f.text[from..f.start(body)];
    let mut out = vec![Edit { at: from..from, text: " {".into() }, Edit { at: f.start(body)..f.end(body), text: format!("return {code}{}\n{indent}}}", f.semi) }];
    if !between.contains('\n') {
        out[1].text.insert_str(0, &format!("\n{inner}"));
    }
    out
}

fn without_braces(f: &File, block: P<Node>, statement: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let value = statement.expression().ok_or("it returns nothing")?;
    let (open, close) = (f.start(block) + 1, f.end(block) - 1);
    let around = [&f.text[open..f.start(statement)], &f.text[f.start(statement) + "return".len()..f.start(value)], f.text[f.end(value)..close].trim_start().trim_start_matches(';')];
    if around.iter().any(|t| !t.trim().is_empty()) {
        return Err("there are comments between the braces".into());
    }
    let mut code = f.moved(&[value], f.start(value)..f.end(value), f.indent(f.start(block)));
    let comma = value.kind() == Kind::BinaryExpression && value.as_binary_expression().operator_token.kind() == Kind::CommaToken;
    if comma || begins_with_brace(value) {
        code = format!("({code})");
    }
    Ok(vec![Edit { at: f.start(block)..f.end(block), text: code }])
}

/// Whether the code of an expression begins with `{`, which would be read as a block.
fn begins_with_brace(mut n: P<Node>) -> bool {
    loop {
        n = match n.kind() {
            Kind::ObjectLiteralExpression => return true,
            Kind::BinaryExpression => n.as_binary_expression().left,
            Kind::ConditionalExpression => n.as_conditional_expression().condition,
            Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NonNullExpression | Kind::AsExpression | Kind::SatisfiesExpression => match n.expression() {
                Some(e) => e,
                None => return false,
            },
            _ => return false,
        }
    }
}

// Template strings

fn plus(n: P<Node>) -> bool {
    n.kind() == Kind::BinaryExpression && n.as_binary_expression().operator_token.kind() == Kind::PlusToken
}

fn is_text(n: P<Node>) -> bool {
    matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral | Kind::TemplateExpression)
}

/// The whole `"a" + b + "c"` around a place in it.
fn sum(n: P<Node>) -> Option<P<Node>> {
    let direct = plus(n) || is_text(n) || n.parent().is_some_and(plus) || n.kind() == Kind::PlusToken;
    let mut top = ast::find_ancestor(n, plus).filter(|_| direct)?;
    while let Some(p) = top.parent().filter(|p| plus(*p) || p.kind() == Kind::ParenthesizedExpression && p.parent().is_some_and(plus)) {
        top = p;
    }
    let mut parts = Vec::new();
    split(top, &mut parts);
    (parts.iter().any(|p| is_text(*p)) && parts.iter().any(|p| !is_text(*p))).then_some(top)
}

fn split(n: P<Node>, out: &mut Vec<P<Node>>) {
    if plus(n) {
        let b = n.as_binary_expression();
        split(b.left, out);
        out.push(b.right());
    } else {
        out.push(n);
    }
}

fn template(f: &mut File, sum: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let mut parts = Vec::new();
    split(sum, &mut parts);
    let mut end = f.start(sum);
    for p in &parts {
        if f.text[end..f.start(*p)].contains(['/', '*']) {
            return Err("there are comments between its parts".into());
        }
        end = f.end(*p);
    }
    // `1 + 2 + "a"` begins with a sum of numbers.
    let first = parts.iter().position(|p| is_text(*p)).unwrap_or(0);
    let is_string = |f: &mut File, n: P<Node>| f.checker.get_type_at_location(n).flags().intersects(tsrs_checker::TypeFlags::StringLike);
    let mut out = String::from("`");
    let mut rest = &parts[..];
    if first > 1 && !is_string(f, parts[0]) {
        let head = &f.text[f.start(parts[0])..f.end(parts[first - 1])];
        out += &format!("${{{head}}}");
        rest = &parts[first..];
    }
    for &p in rest {
        let code = f.slice(p);
        match p.kind() {
            Kind::StringLiteral => out += &escaped(&code[1..code.len() - 1]),
            Kind::NoSubstitutionTemplateLiteral | Kind::TemplateExpression => out += &code[1..code.len() - 1],
            // `"" + a` asks `a` for its value first, `${a}` for its text.
            _ => {
                let t = f.checker.get_type_at_location(p);
                if t.flags().intersects(tsrs_checker::TypeFlags::ESSymbolLike) {
                    return Err("a symbol can't be in a template string".into());
                }
                let inner = ast::skip_parentheses(p);
                out += &format!("${{{}}}", if f.slice(p).len() == f.slice(inner).len() + 2 { f.slice(inner) } else { code });
            }
        }
    }
    out.push('`');
    Ok(vec![Edit { at: f.start(sum)..f.end(sum), text: out }])
}

/// The inside of a quoted string as the inside of a template string.
fn escaped(code: &str) -> String {
    let mut out = String::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(q @ ('\'' | '"')) => out.push(q),
                Some(n) => out.extend(['\\', n]),
                None => {}
            },
            '`' => out += "\\`",
            '$' if chars.peek() == Some(&'{') => out += "\\$",
            c => out.push(c),
        }
    }
    out
}

// Imports

pub fn module_name(module: &str) -> String {
    let last = module.trim_end_matches("/index").rsplit(['/', ':']).find(|p| !p.is_empty()).unwrap_or("module");
    let last = last.split('.').next().unwrap_or(last);
    let mut out = String::new();
    let mut upper = false;
    for c in last.chars() {
        if crate::text::is_name_char(c) {
            out.extend(if upper && !out.is_empty() { c.to_uppercase().collect::<Vec<_>>() } else { vec![c] });
            upper = false;
        } else {
            upper = true;
        }
    }
    if is_identifier(&out) { out } else { "module".into() }
}

fn type_only(clause: P<Node>, f: &File) -> bool {
    f.slice(clause).starts_with("type ") && !f.slice(clause)["type ".len()..].trim_start().starts_with("from ")
}

fn uses(f: &mut File, n: P<Node>) -> Result<Vec<P<Node>>, Refusal> {
    let name = n.name().ok_or("the import has no name")?;
    let symbol = f.checker.get_symbol_at_location_exported(name).ok_or("the import is not known")?;
    let uses: Vec<_> = f.checker.get_references_to_symbol_in_file(f.file, symbol).into_iter().filter(|u| !n.contains(Some(*u))).collect();
    if uses.is_empty() {
        return Err(format!("`{}` is never used", name.text()));
    }
    Ok(uses)
}

fn named(f: &mut File, bindings: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let types = bindings.parent().is_some_and(|c| type_only(c, f));
    let mut edits = Vec::new();
    // Each name, what it is called here, and whether it is only a type.
    let mut names: Vec<(&str, String, bool)> = Vec::new();
    let uses = uses(f, bindings)?;
    let mut mentioned = Vec::new();
    scope::walk(f.file.as_node(), &mut |n| {
        let after_dot = n.parent().is_some_and(|p| match p.kind() {
            Kind::PropertyAccessExpression => p.name() == Some(n),
            Kind::QualifiedName => p.as_qualified_name().right == n,
            _ => false,
        });
        if n.kind() == Kind::Identifier && !after_dot {
            mentioned.push(n.text());
        }
        true
    });
    for u in uses {
        let p = u.parent().unwrap_or(u);
        let line = f.line(f.start(u));
        let member = match p.kind() {
            Kind::PropertyAccessExpression if p.expression() == Some(u) => p.name(),
            Kind::QualifiedName if p.as_qualified_name().left == u => Some(p.as_qualified_name().right),
            _ => None,
        };
        let member = member.filter(|m| m.kind() == Kind::Identifier).ok_or_else(|| format!("line {line} uses `{}` as a whole", u.text()))?;
        if p.parent().is_some_and(|p| p.kind() == Kind::ImportEqualsDeclaration) {
            return Err(format!("line {line} needs the namespace"));
        }
        let name = member.text();
        let known = names.iter().position(|(n, ..)| *n == name);
        let i = known.unwrap_or_else(|| {
            let taken = !is_identifier(name) || mentioned.contains(&name);
            let own = if taken { unique(f, &format!("{}{}{}", u.text(), name[..1].to_uppercase(), &name[1..]), u) } else { name.to_owned() };
            let value = f.checker.get_symbol_at_location_exported(member).map(|s| f.checker.skip_alias(s)).is_none_or(|s| s.flags().intersects(SymbolFlags::Value));
            names.push((name, own, !value));
            names.len() - 1
        });
        let own = &names[i].1;
        let tag = p.parent().is_some_and(|t| matches!(t.kind(), Kind::JsxOpeningElement | Kind::JsxSelfClosingElement | Kind::JsxClosingElement));
        if tag && own.starts_with(|c: char| c.is_lowercase()) {
            return Err(format!("line {line} would be read as an HTML element"));
        }
        edits.push(Edit { at: f.start(p)..f.end(p), text: own.clone() });
    }
    let list: Vec<String> = names
        .iter()
        .map(|(n, own, only)| format!("{}{}", if *only && !types && !f.js { "type " } else { "" }, if n == own { own.clone() } else { format!("{n} as {own}") }))
        .collect();
    edits.push(Edit { at: f.start(bindings)..f.end(bindings), text: format!("{{ {} }}", list.join(", ")) });
    Ok(edits)
}

fn namespace(f: &mut File, bindings: P<Node>, name: &str) -> Result<Vec<Edit>, Refusal> {
    let clause = bindings.parent().ok_or("the import has no names")?;
    if type_only(clause, f) && clause.name().is_some() {
        return Err("a type-only import can't have both a default and a namespace".into());
    }
    let mut edits = Vec::new();
    for &e in bindings.elements() {
        let imported = e.property_name().or(e.name()).ok_or("an import has no name")?;
        if imported.kind() != Kind::Identifier {
            return Err(format!("{} is not a name", f.slice(imported)));
        }
        let access = format!("{name}.{}", imported.text());
        let of = e.name().and_then(|n| f.checker.get_symbol_at_location_exported(n)).map(|s| f.checker.skip_alias(s));
        let asks_for_this = of.is_some_and(|s| s.declarations().iter().any(|d| ast::is_function_like(*d) && d.parameters().first().and_then(|p| p.name()).is_some_and(|n| n.kind() == Kind::Identifier && n.text() == "this")));
        for u in uses(f, e)? {
            let p = u.parent().unwrap_or(u);
            let line = f.line(f.start(u));
            if asks_for_this && p.kind() == Kind::CallExpression && p.expression() == Some(u) {
                return Err(format!("`{}` on line {line} would get the namespace as its `this`", u.text()));
            }
            if matches!(p.kind(), Kind::ExportSpecifier) {
                return Err(format!("line {line} exports `{}`", u.text()));
            }
            let free = f.checker.resolve_name_exported(name, u, SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Namespace | SymbolFlags::Alias, true);
            let ours = |s: P<ast::Symbol>| s.declarations().iter().any(|d| bindings.contains(Some(*d)));
            if free.is_some_and(|s| !ours(s)) {
                return Err(format!("`{name}` already means something on line {line}"));
            }
            let text = if p.kind() == Kind::ShorthandPropertyAssignment { format!("{}: {access}", u.text()) } else { access.clone() };
            edits.push(Edit { at: f.start(u)..f.end(u), text });
        }
    }
    let only_types = !type_only(clause, f) && clause.name().is_none() && bindings.elements().iter().all(|e| f.slice(*e).starts_with("type ") && !f.slice(*e).starts_with("type as "));
    edits.push(Edit { at: f.start(bindings)..f.end(bindings), text: format!("{}* as {name}", if only_types { "type " } else { "" }) });
    Ok(edits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_become_templates() {
        assert_eq!(escaped(r#"it\'s ${a} `b` \n $"#), r"it's \${a} \`b\` \n $");
    }

    #[test]
    fn a_namespace_is_named_after_its_module() {
        for (module, name) in [("./util/date-time", "dateTime"), ("node:fs", "fs"), ("@a/b.js", "b"), ("./x/index", "x"), ("./class", "module"), ("..", "module")] {
            assert_eq!(module_name(module), name, "{module}");
        }
    }

    #[test]
    fn the_last_bracket_ends_the_parameters() {
        assert_eq!(closing("a /* ) */ ) // )\n "), Some(11));
        assert_eq!(closing("// )"), None);
    }
}
