//! A method that needs no object becomes static, and a static one a function beside its class.

use super::hierarchy::{Chosen, chosen, code};
use super::moving::{add_imports, is_module, line, removal, specifier, style, without};
use super::project::{Changed, Usages, edited, name_at, place};
use super::{Edit, File, Refactoring, Refusal, bytes, is_identifier, scope, with_file};
use crate::{Engine, failure, text};
use serde_json::Value;
use std::ops::Range;
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_core::P;

pub const STATIC: &str = "make-static";
pub const FUNCTION: &str = "static-to-function";

pub fn offered(f: &mut File, range: &Range<usize>) -> Option<Refactoring> {
    let n = name_at(f, range).filter(|n| matches!(n.kind(), Kind::Identifier | Kind::PrivateIdentifier))?;
    let m = n.parent().filter(|m| m.kind() == Kind::MethodDeclaration && m.name() == Some(n))?;
    let class = m.parent().filter(|c| c.kind() == Kind::ClassDeclaration && c.name().is_some())?;
    let what = f.slice(n);
    let (title, id, outcome) = if ast::is_static(m) {
        (format!("Convert static '{what}' to function"), FUNCTION, needs_no_class(f, m))
    } else {
        (format!("Make '{what}' static"), STATIC, needs_no_object(f, class, m))
    };
    Some(Refactoring { title, kind: "refactor.rewrite.static", id: id.into(), new_name: None, outcome: outcome.map(|()| Vec::new()) })
}

/// `this` or `super` of the method itself.
pub fn own_this(m: P<Node>) -> Option<P<Node>> {
    let mut found = None;
    scope::walk(m, &mut |n| {
        if matches!(n.kind(), Kind::ThisKeyword | Kind::ThisType | Kind::SuperKeyword) {
            found = found.or(Some(n));
        }
        n == m || !(ast::is_class_like(n) || ast::is_function_like(n) && n.kind() != Kind::ArrowFunction)
    });
    found
}

fn common(f: &File, m: P<Node>) -> Result<(), Refusal> {
    if m.body().is_none() {
        return Err("it has no code of its own".into());
    }
    if m.modifiers().is_some_and(|l| l.nodes().iter().any(|m| m.kind() == Kind::Decorator)) || m.parameters().iter().any(|p| p.modifiers().is_some()) {
        return Err("its decorator can use it in ways that are not visible here".into());
    }
    match own_this(m) {
        Some(t) => Err(format!("line {} uses `{}`", f.line(f.start(t)), f.slice(t))),
        None => Ok(()),
    }
}

fn needs_no_object(f: &mut File, class: P<Node>, m: P<Node>) -> Result<(), Refusal> {
    common(f, m)?;
    let Some(name) = m.name() else { return Err("it has no name".into()) };
    if m.modifier_flags().intersects(ModifierFlags::Override | ModifierFlags::Abstract) {
        return Err("it takes the place of a method of the class above".into());
    }
    let parameters = class.type_parameters();
    if let Some(u) = scope::Facts::of(f, &[m]).uses.iter().find(|u| u.symbol.declarations().iter().any(|d| parameters.contains(d))) {
        return Err(format!("it uses `{}`, a type that each object has its own of", u.node.text()));
    }
    let clauses: Vec<P<Node>> = class.iter_children().into_iter().filter(|c| c.kind() == Kind::HeritageClause).collect();
    for h in clauses.into_iter().flat_map(|c| c.iter_children()) {
        let t = f.checker.get_type_at_location(h);
        if f.checker.get_property_of_type_exported(t, name.text()).is_some() {
            return Err(format!("`{}` asks for it", f.slice(h)));
        }
    }
    let taken = class.members().iter().any(|o| ast::is_static(*o) && o.name().is_some_and(|n| f.slice(n) == f.slice(name)));
    if taken { Err("the class has a static member of that name".into()) } else { Ok(()) }
}

fn needs_no_class(f: &mut File, m: P<Node>) -> Result<(), Refusal> {
    common(f, m)?;
    let mut hidden = None;
    scope::walk(m, &mut |n| {
        if n.kind() == Kind::PropertyAccessExpression
            && let Some(name) = n.name()
        {
            let symbol = f.checker.get_symbol_at_location_exported(name);
            let private = symbol.is_some_and(|s| s.declarations().iter().any(|d| d.modifier_flags().intersects(ModifierFlags::Private | ModifierFlags::Protected)));
            if private || name.kind() == Kind::PrivateIdentifier {
                hidden = hidden.or(Some(name));
            }
        }
        true
    });
    let class = m.parent();
    let closed = class.is_some_and(|c| c.members().iter().any(|m| m.kind() == Kind::Constructor && m.modifier_flags().intersects(ModifierFlags::Private | ModifierFlags::Protected)));
    if closed {
        let name = class.and_then(|c| c.name()).map_or("", |n| n.text());
        scope::walk(m, &mut |n| {
            if n.kind() == Kind::NewExpression {
                hidden = hidden.or(n.expression().filter(|c| c.kind() == Kind::Identifier && c.text() == name));
            }
            true
        });
    }
    if let Some(h) = hidden {
        return Err(format!("line {} uses `{}`, which only works inside the class", f.line(f.start(h)), h.text()));
    }
    let name = m.name().map_or("", |n| n.text().trim_start_matches('#'));
    if !is_identifier(name) {
        return Err(format!("`{name}` can't be the name of a function"));
    }
    Ok(())
}

/// How another file gets a name of the file of the class.
struct Import {
    name: String,
    default: bool,
    exported: bool,
    from: PathBuf,
}

impl Import {
    fn line(&self, f: &File) -> String {
        let style = style(f);
        let module = specifier(Path::new(f.file.file_name()), &self.from, style);
        if self.default {
            return line(f, "import", std::slice::from_ref(&self.name), &module).replacen(&format!("{{ {} }}", self.name), &self.name, 1);
        }
        line(f, "import", std::slice::from_ref(&self.name), &module)
    }
}

/// Everybody who asks for the method through an object or the class asks for `new` then.
fn mentions(e: &Engine, f: &mut File, nodes: &[P<Node>], new: &str, whole: bool, own: &[P<Node>], import: &Import) -> Result<Vec<Edit>, Refusal> {
    let mut edits: Vec<Edit> = Vec::new();
    let mut asks = false;
    // `spyOn(A, "b")`
    if let Some(name) = nodes.first().map(|n| n.text()) {
        let mut text = None;
        scope::walk(f.file.as_node(), &mut |n| {
            if n.kind() == Kind::StringLiteral && n.text() == name && n.parent().is_some_and(|c| c.kind() == Kind::CallExpression && c.arguments().len() > 1) {
                text = text.or(Some(n));
            }
            true
        });
        if let Some(t) = text {
            return Err(format!("{} asks for it by a text", place(e, f, t)));
        }
    }
    for &n in nodes {
        let Some(p) = n.parent() else { continue };
        if own.contains(&p) {
            continue;
        }
        let here = || place(e, f, n);
        if ast::is_declaration(p) && p.name() == Some(n) {
            return Err(if p.kind() == Kind::BindingElement { format!("{} takes it out of an object", here()) } else { format!("{} declares it too", here()) });
        }
        if p.kind() != Kind::PropertyAccessExpression || p.name() != Some(n) {
            return Err(format!("{} asks for it in another way", here()));
        }
        if ast::is_optional_chain(p) {
            return Err(format!("{} asks for it only where there is an object", here()));
        }
        if ast::is_write_access(p) || p.parent().is_some_and(|d| d.kind() == Kind::DeleteExpression) {
            return Err(format!("{} puts something else in its place", here()));
        }
        let Some(object) = p.expression() else { continue };
        if !matches!(object.kind(), Kind::ThisKeyword | Kind::SuperKeyword) && !scope::is_pure(object) && !chain(object) {
            return Err(format!("{} does something to get the object", here()));
        }
        // The name can mean something else right there.
        let file = f.file.as_node();
        let symbol = |f: &mut File, at: P<Node>| f.checker.resolve_name_exported(new, at, SymbolFlags::Value | SymbolFlags::Alias, true);
        let (near, far) = (symbol(f, n), symbol(f, file));
        if near != far {
            return Err(format!("`{new}` means something else at {}", place(e, f, n)));
        }
        asks = true;
        let end = if whole { f.end(n) } else { f.end(object) };
        edits.push(Edit { at: f.start(object)..end, text: new.to_owned() });
    }
    if whole {
        edits.extend(unneeded(f, &edits));
    }
    if asks && Path::new(f.file.file_name()) != import.from {
        if !import.exported {
            return Err(format!("{} is asked for it, and `{}` is not exported", Path::new(f.file.file_name()).file_name().unwrap_or_default().display(), import.name));
        }
        if !is_module(f.file) {
            return Err(format!("{} has no `import`", Path::new(f.file.file_name()).file_name().unwrap_or_default().display()));
        }
        let known = !whole && f.checker.resolve_name_exported(new, f.file.as_node(), SymbolFlags::Value | SymbolFlags::Alias, true).is_some_and(|s| {
            let s = if s.flags().intersects(SymbolFlags::Alias) { f.checker.skip_alias(s) } else { s };
            s.declarations().iter().any(|d| ast::get_source_file_of_node(*d).is_some_and(|x| Path::new(x.file_name()) == import.from))
        });
        let as_type = f.file.statements().nodes().iter().filter(|s| s.kind() == Kind::ImportDeclaration).flat_map(|s| super::moving::specifiers(*s)).any(|s| s.name().is_some_and(|n| n.text() == new) && ast::is_type_only_import_declaration(*s));
        if !known || as_type {
            let line = import.line(f);
            add_imports(f, &[line], &mut edits)?;
        }
    }
    Ok(edits)
}

/// The import of a class of which nothing is asked any more.
fn unneeded(f: &mut File, edits: &[Edit]) -> Option<Edit> {
    let statements: Vec<P<Node>> = f.file.statements().nodes().to_vec();
    let rest: Vec<P<Node>> = statements.iter().copied().filter(|s| s.kind() != Kind::ImportDeclaration).collect();
    let facts = scope::Facts::of(f, &rest);
    let asked = facts.uses.iter().find(|u| edits.iter().any(|e| e.at.start == f.start(u.node)))?.symbol;
    let still = facts.of_symbol(asked).any(|u| !edits.iter().any(|e| e.at.start == f.start(u.node)));
    let specifier = scope::declarations(f, asked).find(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause)).filter(|_| !still)?;
    let statement = statements.iter().copied().find(|s| s.kind() == Kind::ImportDeclaration && s.contains(Some(specifier)))?;
    Some(match without(f, statement, &[specifier]) {
        Some(text) => Edit { at: f.start(statement)..f.end(statement), text },
        None => removal(f, statement, statement),
    })
}

/// `a.b.c`, which only a getter could make do something.
fn chain(n: P<Node>) -> bool {
    match n.kind() {
        Kind::Identifier | Kind::ThisKeyword => true,
        Kind::PropertyAccessExpression | Kind::NonNullExpression | Kind::ParenthesizedExpression => n.expression().is_some_and(chain),
        _ => false,
    }
}

/// A method, its class, and its overloads.
type Found = (P<Node>, P<Node>, Vec<P<Node>>);

fn found(f: &mut File, start: &Value) -> Option<Found> {
    let at = text::offset(f.text, start);
    let n = name_at(f, &(at..at))?;
    let m = n.parent()?;
    let class = m.parent()?;
    let all = class.members().iter().copied().filter(|o| o.kind() == Kind::MethodDeclaration && ast::is_static(*o) == ast::is_static(m) && o.name().is_some_and(|o| f.slice(o) == f.slice(n)));
    let all = all.collect();
    Some((m, class, all))
}

pub fn convert(e: &Engine, uri: &str, start: &Value, usages: &Usages, id: &str) -> Result<Changed, Value> {
    let gone = || failure("the code has changed since this was offered");
    let whole = id == FUNCTION;
    let used_elsewhere = usages.files.iter().any(|(u, _)| u != uri);
    let (new, import, mut here) = with_file(e, uri, |f| {
        let (m, class, all) = found(f, start).ok_or("the code has changed since this was offered")?;
        let class_name = class.name().map_or("", |n| n.text());
        let exported = class.modifier_flags().intersects(ModifierFlags::Export);
        let from = PathBuf::from(f.file.file_name());
        let mut edits = Vec::new();
        if !whole {
            for m in &all {
                // Behind who may see it, in front of what kind it is.
                let modifiers: Vec<P<Node>> = m.modifiers().map(|l| l.nodes().to_vec()).unwrap_or_default();
                let after = modifiers.iter().rfind(|m| matches!(m.kind(), Kind::PublicKeyword | Kind::PrivateKeyword | Kind::ProtectedKeyword | Kind::DeclareKeyword));
                let at = after.map_or(f.start(*m), |a| tsrs_scanner::skip_trivia(f.text, f.end(*a) as u32) as usize);
                edits.push(Edit { at: at..at, text: "static ".into() });
            }
            let default = exported && class.modifier_flags().intersects(ModifierFlags::Default);
            return Ok((class_name.to_owned(), Import { name: class_name.to_owned(), default, exported, from }, edits));
        }
        if all.len() > 1 {
            return Err("it has overloads".to_owned());
        }
        let name = m.name().ok_or("it has no name")?;
        let new = name.text().trim_start_matches('#').to_owned();
        super::extract::named(f, &new, &[f.file.as_node(), m])?;
        let range = f.start(name)..f.end(name);
        let c: Chosen = chosen(f, &range).ok_or("the code has changed since this was offered")?;
        let outer = f.indent(f.start(class)).to_owned();
        let code = code(f, &c, &outer)?;
        let text = as_function(f, m, code.first().ok_or("it has no code")?, used_elsewhere && exported)?;
        edits.extend(code.removed);
        let end = f.end(class);
        edits.push(Edit { at: end..end, text: format!("\n\n{text}") });
        Ok((new.clone(), Import { name: new, default: false, exported, from }, edits))
    })?
    .map_err(|r: Refusal| failure(r))?;
    let mut out = Vec::new();
    for (file, places) in &usages.files {
        let edits = with_file(e, file, |f| {
            let nodes: Vec<P<Node>> = places.iter().filter_map(|p| super::node_at(f, &bytes(f.text, p))).collect();
            let own = if file == uri { found(f, start).map(|(_, _, all)| all).unwrap_or_default() } else { Vec::new() };
            let mut edits = mentions(e, f, &nodes, &new, whole, &own, &import)?;
            if file == uri {
                if whole {
                    // One that calls itself took its calls along.
                    let within: Vec<Range<usize>> = own.iter().map(|m| f.start(*m)..f.end(*m)).collect();
                    if edits.iter().any(|x| within.iter().any(|w| w.contains(&x.at.start))) {
                        return Err("it calls itself".into());
                    }
                }
                edits.append(&mut here);
            }
            Ok(edited(f, file, edits))
        })?;
        out.push(edits.map_err(|r: Refusal| failure(r))?);
    }
    if !here.is_empty() {
        return Err(gone());
    }
    Ok(out)
}

/// `public static async a() {}` as `async function a() {}`.
fn as_function(f: &File, m: P<Node>, text: &str, export: bool) -> Result<String, Refusal> {
    let name = m.name().ok_or("it has no name")?;
    // The comments in front stay, the head is written again.
    let head = f.start(m)..f.end(name);
    let old = f.slice(m).get(..head.len()).unwrap_or("");
    let at = text.find(old).ok_or("its head has a comment in it")?;
    let has = |k: Kind| m.modifiers().is_some_and(|l| l.nodes().iter().any(|m| m.kind() == k));
    let star = if old.contains('*') { "*" } else { "" };
    let new = format!("{}{}function{star} {}", if export { "export " } else { "" }, if has(Kind::AsyncKeyword) { "async " } else { "" }, name.text().trim_start_matches('#'));
    Ok(format!("{}{new}{}", &text[..at], &text[at + old.len()..]))
}
