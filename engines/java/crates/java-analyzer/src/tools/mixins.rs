//! semadex: what a mixin changes. It names the classes and members in annotations, mostly as
//! text, so nothing in its code tells that it needs them.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use classfile::code::{Annotation, CodeClass, ElementValue};
use serde_json::Value;

const PACKAGE: &str = "Lorg/spongepowered/asm/mixin/";

/// The names that a published mod uses at run time: for each mixin, by the text in its source.
#[derive(Default)]
pub struct Names(HashMap<String, HashMap<String, String>>);

impl Names {
    /// Of the reference maps in a jar.
    pub fn read(archive: &Path) -> Names {
        let mut out = Names::default();
        let zip = std::fs::File::open(archive)
            .ok()
            .and_then(|f| zip::ZipArchive::new(f).ok());
        let Some(mut zip) = zip else { return out };
        let maps: Vec<String> = (zip.file_names())
            .filter(|n| n.ends_with(".json") && n.contains("refmap"))
            .map(str::to_owned)
            .collect();
        for name in maps {
            let mut text = String::new();
            let read = zip.by_name(&name).map(|mut f| f.read_to_string(&mut text));
            let Ok(Ok(_)) = read else { continue };
            let map: Value = serde_json::from_str(&text).unwrap_or_default();
            for (class, names) in map["mappings"].as_object().into_iter().flatten() {
                let names = names.as_object().into_iter().flatten();
                let names = names.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())));
                out.0.entry(class.clone()).or_default().extend(names);
            }
        }
        out
    }

    fn of<'a>(&'a self, class: &str, text: &'a str) -> &'a str {
        let names = self.0.get(class);
        names.and_then(|n| n.get(text)).map_or(text, String::as_str)
    }
}

/// A member that a mixin names.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub owner: String,
    pub name: String,
    /// Without one, every overload.
    pub desc: Option<String>,
}

/// The classes and the members that a mixin needs, `None` when the class is none.
pub fn targets(c: &CodeClass, names: &Names) -> Option<(Vec<String>, Vec<Target>)> {
    let mixin = find(&c.annotations, "Mixin;")?;
    let mut classes = Vec::new();
    for (_, value) in &mixin.elements {
        each(value, &mut |v| match v {
            ElementValue::Class(desc) => classes.extend(class_in(desc)),
            ElementValue::Str(s) => {
                let text = String::from_utf16_lossy(s);
                classes.push(names.of(&c.name, &text).replace('.', "/"));
            }
            _ => {}
        });
    }
    let mut out: Vec<Target> = Vec::new();
    let mut add = |owner: Option<String>, name: &str, desc: Option<&str>| {
        let owners = owner.map_or_else(|| classes.clone(), |o| vec![o]);
        out.extend(owners.into_iter().map(|owner| Target {
            owner,
            name: name.to_owned(),
            desc: desc.map(str::to_owned),
        }));
    };
    let plain = |name: &str| name.strip_prefix("shadow$").unwrap_or(name).to_owned();
    for f in &c.fields {
        if find(&f.annotations, "Shadow;").is_some() {
            add(None, &plain(&f.name), Some(&f.descriptor));
        }
    }
    for m in &c.methods {
        let has = |name: &str| find(&m.annotations, name);
        if has("Shadow;").is_some() || has("Overwrite;").is_some() {
            add(None, &plain(&m.name), Some(&m.descriptor));
        }
        let accessor = has("gen/Accessor;").map(|a| (a, &["get", "set", "is"][..]));
        let invoker = has("gen/Invoker;").map(|a| (a, &["call", "invoke"][..]));
        for (a, prefixes) in accessor.into_iter().chain(invoker) {
            let given = a.elements.iter().find_map(|(n, v)| match v {
                ElementValue::Str(s) if n == "value" && !s.is_empty() => {
                    Some(String::from_utf16_lossy(s))
                }
                _ => None,
            });
            let Some(name) = given.or_else(|| without(&m.name, prefixes)) else {
                continue;
            };
            let (owner, name, _) = parts(names.of(&c.name, &name));
            // A field has the type that is given or taken, a constructor returns nothing here.
            let (taken, gives) = m.descriptor[1..].split_once(')').unwrap_or_default();
            let desc = match (prefixes[0], gives) {
                ("get", "V") => Some(taken),
                ("get", _) => Some(gives),
                _ if name == "<init>" => None,
                _ => Some(m.descriptor.as_str()),
            };
            add(owner, &name, desc);
        }
        for a in &m.annotations {
            each_text(a, &mut |key, text| {
                if key != "method" && key != "target" {
                    return;
                }
                let (owner, name, desc) = parts(names.of(&c.name, text));
                // What an injection looks for inside the method is in a class of its own.
                if !name.is_empty() && (key == "method" || owner.is_some()) {
                    add(owner, &name, desc.as_deref());
                }
            });
        }
    }
    // An element that only names a class, as for `NEW`, is one of the classes.
    let owners: Vec<String> = out.iter().map(|t| t.owner.clone()).collect();
    classes.extend(owners);
    for a in c.methods.iter().flat_map(|m| &m.annotations) {
        each_text(a, &mut |key, text| {
            let text = names.of(&c.name, text);
            if key == "target" && text.starts_with('L') && text.ends_with(';') {
                classes.extend(class_in(text));
            } else if key == "target" && !text.contains(['(', ':', ';']) {
                classes.push(text.replace('.', "/"));
            }
        });
    }
    classes.sort();
    classes.dedup();
    Some((classes, out))
}

fn find<'a>(list: &'a [Annotation], name: &str) -> Option<&'a Annotation> {
    let mut list = list.iter();
    list.find(|a| a.desc.strip_prefix(PACKAGE) == Some(name))
}

fn class_in(desc: &str) -> Option<String> {
    let desc = desc.trim_start_matches('[').strip_prefix('L')?;
    desc.strip_suffix(';').map(str::to_owned)
}

/// A value, or the entries of a list.
fn each<'a>(value: &'a ElementValue, f: &mut dyn FnMut(&'a ElementValue)) {
    match value {
        ElementValue::Array(list) => list.iter().for_each(|v| each(v, f)),
        v => f(v),
    }
}

/// The texts in an annotation and in those inside it, with the element that they are given for.
fn each_text(a: &Annotation, f: &mut dyn FnMut(&str, &str)) {
    for (name, value) in &a.elements {
        each(value, &mut |v| match v {
            ElementValue::Str(s) => f(name, &String::from_utf16_lossy(s)),
            ElementValue::Annotation(a) => each_text(a, f),
            _ => {}
        });
    }
}

/// `Lgame/World;tick(I)V` and the shorter ways to write it: owner, name and descriptor. The name
/// is empty when it is a pattern or there is none.
fn parts(text: &str) -> (Option<String>, String, Option<String>) {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let end = text.find(['(', ':']).unwrap_or(text.len());
    let (head, desc) = text.split_at(end);
    let desc = desc.trim_start_matches(':');
    let (owner, name) = match head.split_once(';') {
        Some((owner, name)) => (owner.strip_prefix('L').map(str::to_owned), name),
        None => match head.rsplit_once('.') {
            Some((owner, name)) => (Some(owner.replace('.', "/")), name),
            None => (None, head),
        },
    };
    // `tick*`, `tick+` and `tick{2}` say how many there have to be.
    let name = name.split(['*', '+', '{']).next().unwrap_or("");
    let is_name = !name.contains(['/', '^', '\\']);
    let name = if is_name { name } else { "" };
    let desc = (!desc.is_empty()).then(|| desc.to_owned());
    (owner, name.to_owned(), desc)
}

/// `name` for `getName`, `MAX` for `getMAX`.
fn without(name: &str, prefixes: &[&str]) -> Option<String> {
    let rest = prefixes.iter().find_map(|p| name.strip_prefix(p))?;
    let first = rest.chars().next()?;
    if rest.to_uppercase() == rest {
        return Some(rest.to_owned());
    }
    let after = &rest[first.len_utf8()..];
    Some(first.to_lowercase().chain(after.chars()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_are_written_in_several_ways() {
        let of = |text: &str| {
            let (owner, name, desc) = parts(text);
            [owner.unwrap_or_default(), name, desc.unwrap_or_default()].join("|")
        };
        assert_eq!(of("Lgame/World;tick(I)V"), "game/World|tick|(I)V");
        assert_eq!(of("Lgame/World;time:J"), "game/World|time|J");
        assert_eq!(of("tick"), "|tick|");
        assert_eq!(of("tick*"), "|tick|");
        assert_eq!(of("tick (I) V"), "|tick|(I)V");
        assert_eq!(of("<init>()V"), "|<init>|()V");
        assert_eq!(of("*"), "||");
        assert_eq!(of("Lgame/World;"), "game/World||");
        assert_eq!(without("getName", &["get"]), Some("name".into()));
        assert_eq!(without("getMAX_AGE", &["get"]), Some("MAX_AGE".into()));
    }
}
