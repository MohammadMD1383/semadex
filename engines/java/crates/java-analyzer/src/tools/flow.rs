//! semadex: how a method ends: every `throw` and `return` with where the value comes from, and the
//! exceptions it catches. For code that has no source.

use std::path::{Path, PathBuf};

use classfile::code::{parse_class_code, CodeClass, CodeMethod, Constant};
use classfile::ClassContainer;
use decompiler::flow::{flow, Exit, Origin, Value as Reaches};
use serde_json::{json, Value};

use super::{names, since, Answer, Archive, Args, Tools};

const USAGE: &str =
    "flow TYPE[#method[(parameters)]] [--throws] [--jar JAR|FOLDER]... [--in LIBRARY]...";

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let only_throws = args.flag("--throws");
    let named = !args.values_left("--jar").is_empty();
    let archives = cx.archives(&mut args);
    let wanted = args.done(1, 1)?.remove(0);
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (wanted.as_str(), None),
    };
    let archives = match archives {
        Err(e) if named => return Err(e),
        other => other.unwrap_or_default(),
    };
    let mut found = None;
    if !named {
        let own = outputs(cx.cwd)
            .into_iter()
            .filter_map(|p| Archive::open(p).ok());
        found = own.into_iter().find_map(|a| class(&*a.container, ty));
    }
    found = found.or_else(|| archives.iter().find_map(|a| class(&*a.container, ty)));
    if found.is_none() && !named {
        let jdk = since::jdk_home(cx)?.join("lib/modules");
        let jdk = classfile::JImageContainer::open(jdk);
        found = jdk.and_then(|jdk| class(&jdk, ty));
    }
    let Some(c) = found else {
        let text = format!("no compiled class {ty}; a class of the project has to be built first");
        let data = json!({ "items": [] });
        return Ok(Answer {
            ok: false,
            text,
            data,
        });
    };
    let simple = ty.rsplit('.').next().unwrap_or(ty);
    let hit = |m: &CodeMethod| {
        let Some(member) = member else { return true };
        let (name, params) = match member.split_once('(') {
            Some((name, p)) => (name, Some(format!("({p}").replace(' ', ""))),
            None => (member, None),
        };
        let shown = names::params(&m.descriptor).replace(' ', "");
        (m.name == name || (m.name == "<init>" && name == simple))
            && params.is_none_or(|p| p == shown)
    };
    let mut blocks = Vec::new();
    let mut items = Vec::new();
    for m in c.methods.iter().filter(|m| hit(m)) {
        let Some((text, item)) = one(&c, m, only_throws) else {
            continue;
        };
        // Of a whole class, what says nothing is left out.
        if member.is_some() || item["exits"].as_array().is_some_and(|e| !e.is_empty()) {
            blocks.push(text);
            items.push(item);
        }
    }
    let ok = !blocks.is_empty();
    let text = match (ok, member) {
        (true, _) => blocks.join("\n\n"),
        (false, Some(member)) => format!("{ty} has no method {member}"),
        (false, None) => format!("nothing in {ty} returns or throws a value"),
    };
    let data = json!({ "items": items });
    Ok(Answer { ok, text, data })
}

fn one(c: &CodeClass, m: &CodeMethod, only_throws: bool) -> Option<(String, Value)> {
    let symbol = names::of_method(c, m);
    let throws: Vec<String> = m.exceptions.iter().map(|e| names::dotted(e)).collect();
    let mut lines = vec![symbol.clone()];
    if !throws.is_empty() {
        lines.push(format!("  declares: throws {}", throws.join(", ")));
    }
    let mut item = json!({ "symbol": symbol, "declares": throws, "exits": [], "handlers": [] });
    if m.code.is_none() {
        lines.push("  no code: abstract or native".to_owned());
        return Some((lines.join("\n"), item));
    }
    let flow = match flow(c, m) {
        Ok(flow) => flow,
        Err(e) => {
            tracing::debug!("no flow of {symbol}: {e:?}");
            lines.push("  its code can't be followed".to_owned());
            return Some((lines.join("\n"), item));
        }
    };
    let returns = names::returns(&m.descriptor);
    let mut exits = Vec::new();
    // Compilers repeat a `finally` on every way out.
    let mut seen: Vec<&Exit> = Vec::new();
    for e in &flow.exits {
        if e.values.is_empty() || (only_throws && !e.throws) || seen.contains(&e) {
            continue;
        }
        seen.push(e);
        let word = if e.throws { "throw" } else { "return" };
        let ty = if e.throws { "" } else { &*returns };
        let mut values: Vec<(String, Value)> = Vec::new();
        for v in &e.values {
            let v = value(c, m, v, ty);
            if !values.contains(&v) {
                values.push(v);
            }
        }
        let line = e.line.map_or(String::new(), |l| format!("{l}: "));
        let all: Vec<&str> = values.iter().map(|(text, _)| text.as_str()).collect();
        lines.push(format!("  {line}{word} {}", all.join(" | ")));
        let all: Vec<Value> = values.into_iter().map(|(_, data)| data).collect();
        exits.push(json!({ "kind": word, "line": e.line, "values": all }));
    }
    let mut handlers = Vec::new();
    for h in &flow.handlers {
        let class = h.class.as_deref().map(names::dotted);
        let shown = |n: Option<u16>| n.map_or("?".to_owned(), |n| n.to_string());
        let what = match &class {
            Some(class) => format!("catch {class}"),
            None => "finally".to_owned(),
        };
        if let (Some(from), Some(to)) = (h.from, h.to) {
            lines.push(format!("  {from}-{to}: {what} at {}", shown(h.at)));
        }
        handlers.push(json!({ "class": class, "from": h.from, "to": h.to, "line": h.at }));
    }
    item["exits"] = json!(exits);
    item["handlers"] = json!(handlers);
    Some((lines.join("\n"), item))
}

/// `ty` is the type of what is returned.
fn value(c: &CodeClass, m: &CodeMethod, v: &Reaches, ty: &str) -> (String, Value) {
    let dotted = |i: &u16| c.pool.class_name(*i).map_or("?".to_owned(), class_text);
    let (kind, text) = match &v.origin {
        Origin::Unknown => ("unknown", "?".to_owned()),
        Origin::This => ("this", "this".to_owned()),
        Origin::Parameter(i) => ("parameter", parameter(m, *i)),
        Origin::Caught(class) => {
            let class = class.as_deref().map(names::dotted);
            ("caught", class.unwrap_or_else(|| "anything".to_owned()))
        }
        Origin::Null => ("constant", "null".to_owned()),
        Origin::Int(n) => ("constant", int(*n, ty)),
        Origin::Long(n) => ("constant", n.to_string()),
        Origin::Float(n) => ("constant", n.to_string()),
        Origin::Double(n) => ("constant", n.to_string()),
        Origin::Constant(i) => ("constant", constant(c, *i, ty)),
        Origin::New(i) => ("new", dotted(i)),
        Origin::NewObjects(i) => ("new", dotted(i) + "[]"),
        Origin::NewArrays(i) => ("new", dotted(i)),
        Origin::NewPrimitives(n) => {
            let all = [
                "boolean", "char", "float", "double", "byte", "short", "int", "long",
            ];
            let name = usize::from(*n).checked_sub(4).and_then(|i| all.get(i));
            ("new", format!("{}[]", name.unwrap_or(&"?")))
        }
        Origin::Field(i) => {
            let f = c.pool.member(*i);
            let text = f.map(|f| format!("{}#{}", names::dotted(&f.owner), f.name));
            ("field", text.unwrap_or_default())
        }
        Origin::Call(i) => {
            let f = c.pool.member(*i);
            let text = f.map(|f| {
                let owner = class_text(&f.owner);
                format!("{owner}#{}{}", f.name, names::params(&f.descriptor))
            });
            ("call", text.unwrap_or_default())
        }
        Origin::Dynamic(i) => match c.pool.dynamic(*i) {
            Some((_, "makeConcat" | "makeConcatWithConstants", _)) => {
                ("computed", "joined text".to_owned())
            }
            Some((.., desc)) => ("lambda", names::returns(desc)),
            None => ("unknown", "?".to_owned()),
        },
        Origin::Element => ("element", "of an array".to_owned()),
        Origin::Computed(how) => ("computed", (*how).to_owned()),
    };
    let cast = v.cast.as_ref().map(dotted).filter(|t| *t != text);
    let plain = matches!(kind, "constant" | "this" | "unknown");
    let mut shown = if plain {
        text.clone()
    } else {
        format!("{kind} {text}")
    };
    if let Some(cast) = &cast {
        shown += &format!(" as {cast}");
    }
    let mut data = json!({ "kind": kind, "value": text });
    if let Some(cast) = cast {
        data["cast"] = json!(cast);
    }
    (shown, data)
}

/// The name of a class in the constant pool, which for arrays is a descriptor.
fn class_text(name: &str) -> String {
    match name.starts_with('[') {
        true => names::descriptor(name),
        false => names::dotted(name),
    }
}

fn int(n: i32, ty: &str) -> String {
    match (ty, n) {
        ("boolean", 0) => "false".to_owned(),
        ("boolean", 1) => "true".to_owned(),
        ("char", _) => {
            let c = u32::try_from(n).ok().and_then(char::from_u32);
            c.map_or(n.to_string(), |c| format!("{c:?}"))
        }
        _ => n.to_string(),
    }
}

fn constant(c: &CodeClass, i: u16, ty: &str) -> String {
    match c.pool.get(i) {
        Some(Constant::Int(n)) => int(*n, ty),
        Some(Constant::Long(n)) => n.to_string(),
        Some(Constant::Float(n)) => f32::from_bits(*n).to_string(),
        Some(Constant::Double(n)) => f64::from_bits(*n).to_string(),
        Some(Constant::Str(s)) => format!("{:?}", String::from_utf16_lossy(s)),
        Some(Constant::Class(_)) => {
            let name = c.pool.class_name(i).map(class_text);
            name.unwrap_or_default() + ".class"
        }
        _ => "a constant".to_owned(),
    }
}

fn parameter(m: &CodeMethod, i: usize) -> String {
    let by_position = m.parameter_names.get(i).cloned().flatten();
    let by_variable = || {
        let params = classfile::signature::parse_method_sig(&m.descriptor)?.params;
        let wide =
            |t: &classfile::signature::JType| matches!(&*names::type_text(t), "long" | "double");
        let before: usize = params
            .iter()
            .take(i)
            .map(|t| 1 + usize::from(wide(t)))
            .sum();
        let slot = before + usize::from(!m.is_static());
        let vars = &m.code.as_ref()?.local_variables;
        let var = vars
            .iter()
            .find(|v| v.start == 0 && usize::from(v.slot) == slot)?;
        Some(var.name.clone())
    };
    by_position
        .or_else(by_variable)
        .unwrap_or_else(|| format!("{}", i + 1))
}

/// `a.b.Outer.Inner`, whose file is `a/b/Outer$Inner`.
fn class(from: &dyn ClassContainer, name: &str) -> Option<CodeClass> {
    let mut binary = name.replace('.', "/");
    loop {
        let bytes = from.read_code(&binary).or_else(|| from.read_class(&binary));
        if let Some(c) = bytes.and_then(|b| parse_class_code(&b).ok()) {
            return Some(c);
        }
        let at = binary.rfind('/')?;
        binary.replace_range(at..=at, "$");
    }
}

/// Where the builds of the project put their classes.
fn outputs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut folders = vec![(root.to_owned(), 0)];
    let inside = |p: PathBuf| {
        std::fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
    };
    while let Some((folder, depth)) = folders.pop() {
        for name in ["classes", "test-classes"] {
            out.extend(Some(folder.join("target").join(name)).filter(|p| p.is_dir()));
        }
        for language in inside(folder.join("build/classes")) {
            out.extend(inside(language).filter(|p| p.is_dir()));
        }
        for path in inside(folder).filter(|p| depth < 5 && p.is_dir()) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let skip = name.starts_with('.')
                || matches!(&*name, "build" | "target" | "src" | "node_modules");
            if !skip {
                folders.push((path, depth + 1));
            }
        }
    }
    // The code before its tests.
    out.sort_by_key(|p| (p.to_string_lossy().contains("test"), p.clone()));
    out
}
