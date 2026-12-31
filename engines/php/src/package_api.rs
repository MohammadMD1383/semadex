//! `run package-api`: what a package offers to those who use it.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};

use crate::api::{Api, Class, Member, Signature};

/// So many classes are printed; the data has all.
const PRINTED: usize = 150;

pub fn run(args: &[String], cwd: &Path) -> Result<Value, String> {
    let (package, names) = args.split_first().ok_or("name a package, such as `psr/log`, or a folder")?;
    if let Some(o) = args.iter().find(|a| a.starts_with("--")) {
        return Err(format!("no option `{o}`"));
    }
    let root = cwd.ancestors().find(|d| d.join("composer.json").is_file()).unwrap_or(cwd);
    let places = [cwd.join(package), root.join("vendor").join(package)];
    let dir = places.iter().find(|p| p.is_dir()).ok_or_else(|| format!("{package} is not in vendor/ and is no folder; `semadex run packages` lists what is installed"))?;
    let dir = crate::process::try_canonical(dir).map_err(|e| e.to_string())?;
    let api = Api::read(&dir);
    if names.is_empty() { Ok(all(&api, package)) } else { named(&api, names, package) }
}

fn all(api: &Api, package: &str) -> Value {
    let open: Vec<(&String, &Class)> = api.classes.iter().filter(|(_, c)| !c.notes.internal).collect();
    let mut text: Vec<String> = Vec::new();
    for (_, c) in open.iter().take(PRINTED) {
        let count = c.members.values().filter(|m| m.what == "method" && !m.protected && !m.notes.internal).count();
        let methods = if count == 0 { String::new() } else { format!("  ({count} public methods)") };
        text.push(format!("{}{methods}{}", head(api, c), old(&c.notes.deprecated)));
    }
    if open.len() > PRINTED {
        text.push(format!("… and {} more; --json has all", open.len() - PRINTED));
    }
    let functions: Vec<String> = api.functions.values().filter(|f| !f.notes.internal).map(|f| format!("function {}{}{}", f.shown, signature(&f.signature), old(&f.notes.deprecated))).collect();
    text.extend(functions.iter().take(PRINTED).cloned());
    let constants: Vec<String> = api.constants.iter().map(|(n, (v, _))| format!("const {n} = {v}")).collect();
    text.extend(constants.iter().take(PRINTED).cloned());
    if text.is_empty() {
        text.push("nothing that other code could use was found there".into());
    } else {
        text.push(format!("\nThe members of one: semadex run package-api {package} NAME"));
    }
    let classes: Vec<Value> = open.iter().map(|(_, c)| json!({"name": c.shown, "kind": c.what, "deprecated": c.notes.deprecated.is_some()})).collect();
    json!({"ok": true, "text": text.join("\n"), "data": {"classes": classes, "functions": functions, "constants": constants}})
}

fn named(api: &Api, names: &[String], package: &str) -> Result<Value, String> {
    let (mut text, mut data) = (Vec::new(), Vec::new());
    for name in names {
        let (name, member) = name.split_once("::").map_or((name.as_str(), None), |(c, m)| (c, Some(m.trim_start_matches('$').trim_end_matches("()"))));
        let wanted = name.trim_start_matches('\\').to_lowercase();
        let ends = |full: &str| full == wanted || full.ends_with(&format!("\\{wanted}"));
        let classes: Vec<&String> = api.classes.keys().filter(|k| ends(k)).collect();
        let functions: Vec<_> = api.functions.iter().filter(|(k, _)| ends(k)).collect();
        if classes.is_empty() && functions.is_empty() {
            return Err(format!("{package} has no class or function `{name}`"));
        }
        for (_, f) in functions {
            text.push(format!("function {}{}{}", f.shown, signature(&f.signature), old(&f.notes.deprecated)));
            data.push(json!({"name": f.shown, "kind": "function"}));
        }
        for key in classes {
            let class = &api.classes[key];
            text.push(format!("{}{}", head(api, class), old(&class.notes.deprecated)));
            let keys: BTreeSet<String> = api.above(key).iter().filter_map(|c| api.class(c)).flat_map(|c| c.members.keys().cloned()).collect();
            let mut members: Vec<&Member> = keys.iter().filter_map(|k| api.member(key, k)).filter(|m| !m.notes.internal).collect();
            if let Some(member) = member {
                members.retain(|m| m.shown.trim_start_matches([':', '$']).trim_end_matches("()").eq_ignore_ascii_case(member));
                if members.is_empty() {
                    return Err(format!("{} has no `{member}`", class.shown));
                }
            }
            let order = |m: &Member| ["constant", "case", "property", "method"].iter().position(|w| *w == m.what);
            members.sort_by_key(|m| (m.protected, order(m)));
            let shown: Vec<String> = members.iter().map(|m| one(m)).collect();
            text.extend(shown.iter().map(|m| format!("  {m}")));
            data.push(json!({"name": class.shown, "kind": class.what, "members": shown}));
        }
    }
    // What a parent in another package has isn't known here.
    Ok(json!({"ok": true, "text": text.join("\n"), "data": data}))
}

/// `final class A\B extends C`
fn head(api: &Api, c: &Class) -> String {
    let words = [(c.is_final && c.what != "enum", "final "), (c.is_abstract && c.what == "class", "abstract "), (c.readonly, "readonly ")];
    let words: String = words.iter().filter(|(is, _)| *is).map(|(_, w)| *w).collect();
    let parents: Vec<String> = c.parents.iter().map(|p| api.class(p).map_or_else(|| p.clone(), |c| c.shown.clone())).collect();
    let above = if parents.is_empty() { String::new() } else { format!(": {}", parents.join(", ")) };
    format!("{words}{} {}{above}", c.what, c.shown)
}

fn one(m: &Member) -> String {
    let name = m.shown.trim_start_matches(':').trim_end_matches("()");
    let seen = if m.protected { "protected " } else { "" };
    let words = [(m.is_final, "final "), (m.is_abstract, "abstract "), (m.is_static, "static "), (m.readonly, "readonly ")];
    let words: String = words.iter().filter(|(is, _)| *is && m.what != "constant" && m.what != "case").map(|(_, w)| *w).collect();
    let hint = m.hint.as_ref().map(|t| format!("{} ", t.shown)).unwrap_or_default();
    let value = m.value.as_ref().map(|v| format!(" = {}", v.lines().next().unwrap_or(""))).unwrap_or_default();
    let what = match m.what {
        "constant" => "const ",
        "case" => "case ",
        "method" => "function ",
        _ => "",
    };
    let signature = m.signature.as_ref().map(signature).unwrap_or_default();
    format!("{seen}{words}{what}{hint}{name}{signature}{value}{}", old(&m.notes.deprecated))
}

fn signature(s: &Signature) -> String {
    let params: Vec<String> = s
        .params
        .iter()
        .map(|p| {
            let hint = p.hint.as_ref().map(|t| format!("{} ", t.shown)).unwrap_or_default();
            let default = p.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
            format!("{hint}{}{}${}{default}", if p.by_ref { "&" } else { "" }, if p.variadic { "..." } else { "" }, p.name.trim_start_matches('$'))
        })
        .collect();
    let returns = s.returns.as_ref().map(|t| format!(": {}", t.shown)).unwrap_or_default();
    format!("({}){returns}", params.join(", "))
}

fn old(deprecated: &Option<String>) -> String {
    match deprecated {
        Some(why) if why.trim().is_empty() => "  deprecated".into(),
        Some(why) => format!("  deprecated: {}", why.trim().lines().next().unwrap_or("")),
        None => String::new(),
    }
}
