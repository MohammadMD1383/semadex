//! Members of a class go down, into the classes that extend it.

use super::hierarchy::{Chosen, chosen, code, insert, remaining, slots};
use super::moving::{self, Leaving, add_imports, declared_names, has_jsx, is_module, line, specifier, style, take_imports};
use super::project::{place, several, usages};
use super::scope::{self, Facts, visible};
use super::{File, Refactoring, Refusal, bytes, changes, node_at, with_file};
use crate::{Answer, Engine, failure, heritage, text};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node};
use tsrs_core::P;

pub const ID: &str = "push-down";

pub fn offered(f: &mut File, range: &Range<usize>) -> Option<Refactoring> {
    let c = chosen(f, range)?;
    let class = c.class.name()?.text();
    // The classes below are looked for when it is picked, since any file can have one.
    let names = c.names(f);
    let list = if names.len() > 3 { format!("{} members", names.len()) } else { names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ") };
    let outcome = check(f, &c, class).map(|()| Vec::new());
    Some(Refactoring { title: format!("Push {list} down from '{class}'"), kind: "refactor.move.down", id: ID.into(), new_name: None, outcome })
}

/// Whether the members can do without the class they are in.
fn check(f: &mut File, c: &Chosen, class: &str) -> Result<(), Refusal> {
    let names = c.names(f);
    for &m in &c.members {
        let at = f.line(f.start(m));
        if !matches!(m.kind(), Kind::PropertyDeclaration | Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor) {
            return Err(format!("line {at} is part of what makes this class; only fields, methods and accessors can go"));
        }
        let Some(n) = m.name().filter(|n| n.kind() != Kind::ComputedPropertyName) else { return Err(format!("the name on line {at} is computed")) };
        if n.kind() == Kind::PrivateIdentifier {
            return Err(format!("`{}` only works in the class that declares it", n.text()));
        }
        if ast::is_static(m) {
            return Err(format!("`{}` is static, so it is asked of `{class}` itself", n.text()));
        }
        if m.modifier_flags().intersects(ModifierFlags::Override) {
            return Err(format!("`{}` takes the place of one further up, which `{class}` would then have", n.text()));
        }
        let mut private = None;
        scope::walk(m, &mut |n| {
            if n.kind() == Kind::PrivateIdentifier {
                private = Some(n);
            }
            true
        });
        if let Some(p) = private {
            return Err(format!("line {} uses `{}`, which only works in the class that declares it", f.line(f.start(p)), p.text()));
        }
    }
    if let Some(r) = remaining(c, &names).first() {
        return Err(format!("line {} of `{class}` uses `{}`", f.line(f.start(*r)), r.text()));
    }
    let parameters = c.class.type_parameters();
    if let Some(u) = Facts::of(f, &c.members).uses.iter().find(|u| u.symbol.declarations().iter().any(|d| parameters.contains(d))) {
        return Err(format!("it uses `{}`, a type that only `{class}` has", u.node.text()));
    }
    // What a class above or an interface asks for.
    for h in heritage_of(c.class) {
        let t = f.checker.get_type_at_location(h);
        if let Some(n) = names.iter().find(|n| f.checker.get_property_of_type_exported(t, n).is_some()) {
            return Err(format!("`{}` asks `{class}` for `{n}`", f.slice(h)));
        }
    }
    Ok(())
}

fn heritage_of(class: P<Node>) -> Vec<P<Node>> {
    let mut out = Vec::new();
    for c in class.iter_children() {
        if c.kind() == Kind::HeritageClause {
            out.extend(c.iter_children());
        }
    }
    out
}

/// Fields of the class that go on being private there, though the members need them below.
fn opened(f: &File, c: &Chosen) -> Vec<P<Node>> {
    let own = c.class.name().map(|n| n.text());
    let mut used: Vec<&str> = Vec::new();
    for &m in &c.members {
        scope::walk(m, &mut |n| {
            if n.kind() == Kind::PropertyAccessExpression && n.expression().is_some_and(|o| o.kind() == Kind::ThisKeyword || o.kind() == Kind::Identifier && own == Some(o.text())) {
                used.extend(n.name().map(|n| n.text()));
            }
            true
        });
    }
    let stays = c.class.members().iter().filter(|m| !c.members.contains(m) && m.name().is_some_and(|n| used.contains(&f.slice(n))));
    stays.filter_map(|m| m.modifiers()).flat_map(|l| l.nodes().iter().copied()).filter(|m| m.kind() == Kind::PrivateKeyword).collect()
}

/// A place that asks an object of the class itself for a member, and not one of a class below.
fn asks_above(e: &Engine, f: &mut File, n: P<Node>, own: (&str, usize), below: &[(String, usize)]) -> Option<String> {
    let here = Some(place(e, f, n));
    let p = n.parent()?;
    if ast::is_declaration(p) && p.name() == Some(n) && p.parent().is_some_and(|c| ast::is_class_like(c)) {
        return None;
    }
    if p.kind() != Kind::PropertyAccessExpression || p.name() != Some(n) {
        return here;
    }
    let object = p.expression()?;
    let is_own = |f: &File, d: P<Node>| ast::get_source_file_of_node(d).is_some_and(|s| Path::new(s.file_name()) == Path::new(own.0)) && d.name().is_some_and(|n| tsrs_astnav::get_start_of_node(n, ast::get_source_file_of_node(d).unwrap_or(f.file), false) as usize == own.1);
    match object.kind() {
        // That of the class itself was looked at, and the members take theirs along.
        Kind::ThisKeyword => return None,
        Kind::SuperKeyword => {
            let class = ast::find_ancestor(object, ast::is_class_like)?;
            let at = class.name().map_or(0, |n| f.start(n));
            let direct = below.iter().any(|(u, s)| crate::text::path_of(u).is_some_and(|p| p == Path::new(f.file.file_name())) && *s == at);
            return if direct { here } else { None };
        }
        _ => {}
    }
    let t = f.checker.get_type_at_location(object);
    let class = t.symbol().and_then(|s| s.declarations().iter().copied().find(|d| ast::is_class_like(*d)));
    match class {
        Some(d) if !is_own(f, d) => None,
        _ => here,
    }
}

/// What the members need in another file.
fn needs(f: &mut File, c: &Chosen, new: &Path) -> Result<Needs, Refusal> {
    let old = PathBuf::from(f.file.file_name());
    let inside = Facts::of(f, &c.members);
    let within = |d: P<Node>| c.members.iter().any(|m| m.contains(Some(d)));
    let statements: Vec<P<Node>> = f.file.statements().nodes().to_vec();
    let (mut ours, mut global): (Vec<(&str, bool)>, Vec<String>) = Default::default();
    for u in &inside.uses {
        let own: Vec<P<Node>> = scope::declarations(f, u.symbol).collect();
        let name = u.node.text();
        if own.iter().any(|d| within(*d)) {
            continue;
        }
        if own.is_empty() {
            global.push(name.to_owned());
            continue;
        }
        if own.iter().any(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause | Kind::NamespaceImport | Kind::ImportEqualsDeclaration)) {
            continue;
        }
        let Some(&s) = statements.iter().find(|s| declared_names(**s).iter().any(|n| n.text() == name)) else { return Err(format!("it uses `{name}`, which only exists here")) };
        if s.modifier_flags().intersects(ModifierFlags::Default) {
            return Err(format!("it uses `{name}`, the default export of this file"));
        }
        let is_type = ast::is_part_of_type_node(u.node);
        match ours.iter_mut().find(|(n, _)| *n == name) {
            Some((_, t)) => *t &= is_type,
            None => ours.push((name, is_type)),
        }
    }
    let code: Vec<P<Node>> = statements.iter().copied().filter(|s| s.kind() != Kind::ImportDeclaration && *s != c.class).collect();
    let exports: Vec<P<Node>> = code.iter().copied().filter(|s| s.kind() == Kind::ExportDeclaration).collect();
    let (_, listed) = moving::uses(f, &exports);
    let mut stay = code;
    stay.extend(c.rest());
    let outside = Facts::of(f, &stay);
    let taken = take_imports(f, &statements, &Leaving { inside: &inside, outside: &outside, listed: &listed, jsx: has_jsx(&c.members), new })?;
    let (mut here, mut imports) = (taken.edits, taken.imports);
    if !ours.is_empty() {
        let names: Vec<&str> = ours.iter().map(|(n, _)| *n).collect();
        here.extend(moving::exports(f, &statements, &names));
        let list: Vec<String> = ours.iter().map(|(n, is_type)| if *is_type && !f.js { format!("type {n}") } else { (*n).to_owned() }).collect();
        let style = style(f);
        imports.push(line(f, "import", &list, &specifier(new, &old, style)));
    }
    Ok(Needs { here, imports, global })
}

struct Needs {
    here: Vec<super::Edit>,
    imports: Vec<String>,
    global: Vec<String>,
}

pub fn resolve(e: &Engine, action: &Value) -> Answer {
    let data = &action["data"];
    let uri = data["uri"].as_str().unwrap_or("");
    let gone = || failure("the code has changed since this was offered");
    let find = |f: &mut File| chosen(f, &bytes(f.text, &data["range"])).ok_or_else(gone);
    let (class, class_at, names, file, jsx, module, members) = with_file(e, uri, |f| {
        let c = find(f)?;
        let name = c.class.name().ok_or_else(gone)?;
        check(f, &c, name.text()).map_err(failure)?;
        let at: Vec<Value> = c.members.iter().filter_map(|m| m.name()).map(|n| text::position(f.text, f.start(n))).collect();
        let range = text::range(f.text, f.start(name), f.end(name));
        Ok::<_, Value>((range, f.start(name), c.names(f).iter().map(|n| n.to_string()).collect::<Vec<_>>(), PathBuf::from(f.file.file_name()), has_jsx(&c.members), is_module(f.file), at))
    })??;
    // The classes right below.
    let below = heritage::subtypes(e, &json!({"uri": uri, "selectionRange": class}))?;
    let mut targets: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for t in below.as_array().into_iter().flatten() {
        targets.entry(t["uri"].as_str().unwrap_or("").to_owned()).or_default().push(t["selectionRange"]["start"].clone());
    }
    if targets.is_empty() {
        return Err(failure("no class extends this one"));
    }
    let mut direct: Vec<(String, usize)> = Vec::new();
    for (u, all) in &targets {
        let t = e.text(u).unwrap_or_default();
        direct.extend(all.iter().map(|p| (u.clone(), text::offset(&t, p))));
    }
    // Who asks for them.
    let own_file = file.to_string_lossy().into_owned();
    let mut asked = Vec::new();
    for m in &members {
        for (u, places) in &usages(e, uri, m)?.files {
            asked.extend(with_file(e, u, |f| {
                let nodes: Vec<P<Node>> = places.iter().filter_map(|p| node_at(f, &bytes(f.text, p))).collect();
                nodes.into_iter().filter_map(|n| asks_above(e, f, n, (&own_file, class_at), &direct)).collect::<Vec<_>>()
            })?);
        }
    }
    if !asked.is_empty() {
        return Err(failure(format!("it is asked of the class above at {}", several(asked))));
    }
    let mut here = Vec::new();
    let mut out = serde_json::Map::new();
    let mut taken = 0;
    for (u, at) in &direct {
        let same = u == uri;
        let find_class = |f: &mut File| super::fixes::at(f, &(*at..*at)).and_then(|n| n.parent()).filter(|c| ast::is_class_like(*c)).ok_or_else(|| failure("a class below has no name"));
        // One that has its own needs no other.
        let (slots, has) = with_file(e, u, |f| {
            let class = find_class(f)?;
            let own: Vec<bool> = names.iter().map(|n| class.members().iter().any(|m| m.name().is_some_and(|k| f.slice(k) == n))).collect();
            if own.iter().any(|o| *o) && !own.iter().all(|o| *o) {
                return Err(failure(format!("{} has some of them already", place(e, f, class))));
            }
            if !same && !(module && is_module(f.file)) {
                return Err(failure("a class below is in another file, and one of the two has no `import` or `export`"));
            }
            if jsx && Path::new(f.file.file_name()).extension().is_some_and(|x| x == "ts" || x == "mts" || x == "cts") {
                return Err(failure("it has JSX in it, which needs a `.tsx` file"));
            }
            Ok((slots(f, class).map_err(failure)?, own[0]))
        })??;
        if has {
            continue;
        }
        taken += 1;
        let target = text::path_of(u).ok_or_else(gone)?;
        let (mut edits, imports, global) = with_file(e, uri, |f| {
            let c = find(f)?;
            let code = code(f, &c, &slots.indent).map_err(failure)?;
            let edits = insert(&slots, &code);
            if same {
                let class = find_class(f)?;
                let inside = Facts::of(f, &c.members);
                for x in &inside.uses {
                    let own = scope::declarations(f, x.symbol).any(|d| c.members.iter().any(|m| m.contains(Some(d))));
                    if !own && !visible(f, x.symbol, x.node.text(), class) {
                        return Err(failure(format!("`{}` can't be reached from a class below", x.node.text())));
                    }
                }
                return Ok((edits, Vec::new(), Vec::new()));
            }
            let needs = needs(f, &c, &target).map_err(failure)?;
            for x in needs.here {
                if !here.iter().any(|h: &super::Edit| h.at == x.at && h.text == x.text) {
                    here.push(x);
                }
            }
            Ok((edits, needs.imports, needs.global))
        })??;
        if same {
            here.append(&mut edits);
            continue;
        }
        let changed = with_file(e, u, |f| {
            let class = find_class(f)?;
            if let Some(n) = global.iter().find(|n| !f.name_is_free(n, &[class])) {
                return Err(failure(format!("`{n}` means something else in the file of a class below")));
            }
            // Two classes of one file import once.
            if out.contains_key(u) {
                return Ok(changes(f, u, edits)["changes"][u].take());
            }
            add_imports(f, &imports, &mut edits).map_err(failure)?;
            Ok(changes(f, u, edits)["changes"][u].take())
        })??;
        match out.get_mut(u).and_then(Value::as_array_mut) {
            Some(all) => all.extend(changed.as_array().into_iter().flatten().cloned()),
            None => _ = out.insert(u.clone(), changed),
        }
    }
    if taken == 0 {
        return Err(failure("every class below has its own already"));
    }
    let own = with_file(e, uri, |f| {
        let c = find(f)?;
        here.extend(code(f, &c, "").map_err(failure)?.removed);
        here.extend(opened(f, &c).into_iter().map(|w| super::Edit { at: f.start(w)..f.end(w), text: "protected".into() }));
        Ok::<_, Value>(changes(f, uri, here)["changes"][uri].take())
    })??;
    out.insert(uri.to_owned(), own);
    let mut action = action.clone();
    action["edit"] = json!({"changes": out});
    Ok(action)
}
