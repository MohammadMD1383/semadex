//! `textDocument/implementation` for properties. tsrs searches the whole project once more for each
//! place that it finds, which takes ten seconds for the `x` of a drawing program. The places that
//! give a property its value are among its usages.

use crate::refactor::{File, with_file};
use crate::{Answer, Engine, commonjs, text};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tsrs_ast::{Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_core::P;

pub fn answer(e: &Engine, p: &Value) -> Option<Answer> {
    let uri = p["textDocument"]["uri"].as_str().filter(|u| !commonjs::is_js(u))?;
    let is_property = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = name_at(f, at)?;
        // `{ x }` is a variable too.
        if n.parent().is_some_and(|p| p.kind() == Kind::ShorthandPropertyAssignment) {
            return None;
        }
        let flags = f.checker.get_symbol_at_location_exported(n)?.flags();
        (flags.intersects(SymbolFlags::Property | SymbolFlags::Accessor) && !flags.intersects(SymbolFlags::Method | SymbolFlags::Function)).then_some(())
    });
    is_property.ok().flatten()?;
    let mut asked = p.clone();
    asked["context"] = json!({"includeDeclaration": true});
    let found = e.usages(&asked).ok()?;
    let mut files: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for l in found.as_array()? {
        files.entry(l["uri"].as_str()?).or_default().push(l);
    }
    let mut out: Vec<Value> = Vec::new();
    for (uri, all) in files {
        let kept = with_file(e, uri, |f| {
            let lines = text::Index::new(f.text);
            let gives = |l: &&Value| name_at(f, lines.offset(&l["range"]["start"])).is_some_and(gives_a_value);
            all.into_iter().filter(gives).cloned().collect::<Vec<_>>()
        });
        let mut kept = kept.ok()?;
        kept.sort_by_key(|l| (l["range"]["start"]["line"].as_u64(), l["range"]["start"]["character"].as_u64()));
        out.extend(kept);
    }
    (!out.is_empty()).then(|| Ok(out.into()))
}

fn name_at(f: &File, at: usize) -> Option<P<Node>> {
    Some(tsrs_astnav::get_touching_property_name(f.file, at as u32))
}

fn gives_a_value(n: P<Node>) -> bool {
    let Some(p) = n.parent().filter(|p| p.name() == Some(n)) else { return false };
    let is_ambient = || p.flags().intersects(tsrs_ast::NodeFlags::Ambient) || tsrs_ast::has_syntactic_modifier(p, ModifierFlags::Abstract);
    match p.kind() {
        Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment | Kind::JsxAttribute => true,
        Kind::PropertyDeclaration | Kind::MethodDeclaration | Kind::GetAccessor | Kind::SetAccessor => !is_ambient() && p.parent().is_none_or(|o| o.kind() != Kind::InterfaceDeclaration),
        Kind::Parameter => tsrs_ast::has_syntactic_modifier(p, ModifierFlags::ParameterPropertyModifier),
        _ => false,
    }
}
