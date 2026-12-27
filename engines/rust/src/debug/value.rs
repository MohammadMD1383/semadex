//! Values as Rust writes them, put together from the parts a debugger gives.

use serde_json::{Value, json};

/// Levels, entries and letters shown of one value.
const DEEP: usize = 4;
const MANY: usize = 20;
const LONG: usize = 1000;

/// Parts of a value: variables behind a reference, at most so many.
pub type Parts<'a> = dyn Fn(u64, usize) -> Vec<Value> + 'a;

/// `Vec` for `alloc::vec::Vec<shop::Item, alloc::alloc::Global>`; for a variant, its own name.
pub fn bare(kind: &str) -> &str {
    let mut depth = 0;
    let mut from = 0;
    let mut end = kind.len();
    for (i, c) in kind.char_indices() {
        match c {
            '<' => {
                if depth == 0 {
                    end = i;
                }
                depth += 1;
            }
            '>' if !kind[..i].ends_with('-') => depth -= 1,
            ':' if depth == 0 => {
                from = i + 1;
                end = kind.len();
            }
            _ => {}
        }
    }
    &kind[from..end.max(from)]
}

/// `shop::run` for `shop::run<alloc::vec::Vec<u8>>`. `<shop::Cart as Drop>::drop` stays as it is.
pub fn without_generics(name: &str) -> String {
    let (mut out, mut depth) = (String::new(), 0);
    let mut before = ' ';
    for (i, c) in name.char_indices() {
        match c {
            '<' if i == 0 || name[..i].ends_with("::<") => return name.to_owned(),
            '<' => depth += 1,
            '>' if before != '-' => depth -= 1,
            c if depth == 0 => out.push(c),
            _ => {}
        }
        before = c;
    }
    out
}

pub fn render(v: &Value, parts: &Parts) -> String {
    let mut s = at(v, parts, DEEP, MANY);
    if let Some((i, _)) = s.char_indices().nth(LONG) {
        s.truncate(i);
        s.push('…');
    }
    s
}

/// The same with up to so many entries of everything.
pub fn render_all(v: &Value, parts: &Parts, many: usize) -> String {
    at(v, parts, 3 * DEEP, many)
}

fn at(v: &Value, parts: &Parts, deep: usize, many: usize) -> String {
    // Results of `evaluate` have a result instead of a value.
    let text = v["value"].as_str().or(v["result"].as_str()).unwrap_or("");
    let kind = v["type"].as_str().unwrap_or("");
    let name = bare(kind);
    let reference = v["variablesReference"].as_u64().unwrap_or(0);
    if reference == 0 {
        return match kind {
            // GDB: 233 '\xe9'
            "char" => text.split(' ').next().and_then(|n| char::from_u32(n.parse().ok()?)).map_or(text.to_owned(), |c| format!("{c:?}")),
            // GDB: 3
            "f32" | "f64" if text.parse::<i64>().is_ok() => format!("{text}.0"),
            _ if text.is_empty() => {
                if name.is_empty() {
                    "()".into()
                } else {
                    name.to_owned()
                }
            }
            // A variant without data comes with its full path.
            _ => match text.strip_prefix(kind).and_then(|r| r.strip_prefix("::")) {
                Some(variant) if !kind.is_empty() => variant.to_owned(),
                _ => text.to_owned(),
            },
        };
    }
    let slice = kind.trim_start_matches("&mut ").trim_start_matches('&').starts_with('[');
    if kind.starts_with(['*', '&']) && !(slice && text.contains("size=")) {
        let all = parts(reference, 2);
        return match &all[..] {
            [one] if !matches!(one["type"].as_str(), None | Some("()")) => format!("&{}", at(one, parts, deep, many)),
            _ => text.to_owned(),
        };
    }
    // Strings that are not on the stack come as bytes.
    if kind.contains("<str") && matches!(name, "Rc" | "Arc" | "Box") {
        let inner = parts(reference, 1).into_iter().next().unwrap_or_default();
        let bytes = parts(inner["variablesReference"].as_u64().unwrap_or(0), LONG);
        let bytes: Vec<u8> = bytes.iter().filter_map(|b| b["value"].as_str()?.split(' ').next()?.parse().ok()).collect();
        return format!("{name}({:?})", String::from_utf8_lossy(&bytes));
    }
    let size: Option<usize> = text.split_once("size=").and_then(|(_, n)| n.split([')', ',', ' ']).next()?.parse().ok());
    let map = name.ends_with("Map");
    let set = name.ends_with("Set");
    if deep == 0 {
        // Which variant it is stands in its only part.
        let one = parts(reference, 2);
        if let [one] = &one[..]
            && let (Some(n), Some(t)) = (one["name"].as_str(), one["type"].as_str())
            && t.strip_prefix(kind).is_some_and(|r| r.strip_prefix("::") == Some(n))
        {
            let within = one["variablesReference"].as_u64().unwrap_or(0);
            return if within == 0 || parts(within, 1).is_empty() { n.to_owned() } else { format!("{n} {{…}}") };
        }
        return match size {
            Some(0) => {
                if map || set {
                    "{}".into()
                } else {
                    "[]".into()
                }
            }
            Some(n) => format!("{name}({n} entries)"),
            None if kind.starts_with(['(', '[']) => "…".into(),
            None => format!("{name} {{…}}"),
        };
    }
    let list = kind.starts_with('[') || size.is_some();
    let name = if name.starts_with("{closure_env") { "closure" } else { name };
    let all = parts(reference, if map { 2 * many } else { many } + 1);
    if list {
        let more = |shown: usize| {
            let total = size.or_else(|| kind.rsplit_once("; ")?.1.trim_end_matches(']').parse().ok()).unwrap_or(shown);
            if total > shown {
                format!(", … {} more", total - shown)
            } else if all.len() > many && !map {
                ", …".into()
            } else {
                String::new()
            }
        };
        if map {
            let pairs: Vec<String> = all
                .chunks(2)
                .take(many)
                .map(|p| format!("{}: {}", at(&p[0], parts, deep - 1, many), p.get(1).map_or("?".into(), |v| at(v, parts, deep - 1, many))))
                .collect();
            return format!("{{{}{}}}", pairs.join(", "), more(pairs.len()));
        }
        let items: Vec<String> = all.iter().take(many).map(|p| at(p, parts, deep - 1, many)).collect();
        let (open, close) = if set { ('{', '}') } else { ('[', ']') };
        let by = if slice && kind.starts_with('&') { "&" } else { "" };
        return format!("{by}{open}{}{}{close}", items.join(", "), more(items.len()));
    }
    // `Box<[u8]>` has the entries as its own parts.
    if name == "Box"
        && kind.contains("Box<[")
        && all.iter().all(|p| p["name"].as_str().is_some_and(|n| n.trim_matches(['[', ']']).parse::<u32>().is_ok()))
    {
        let items: Vec<String> = all.iter().take(many).map(|p| at(p, parts, deep - 1, many)).collect();
        return format!("Box([{}{}])", items.join(", "), if all.len() > many { ", …" } else { "" });
    }
    let field = |n: &str| all.iter().find(|p| p["name"] == json!(n));
    // Wrappers whose own fields say nothing.
    let inner = match name {
        "Box" | "Rc" | "Arc" | "Cell" | "RefCell" | "UnsafeCell" | "Ref" | "RefMut" => field("value"),
        "Mutex" | "RwLock" => field("data"),
        // What a lock gives leads to the lock.
        "MutexGuard" | "RwLockWriteGuard" if kind.starts_with("std::") => field("lock"),
        "RwLockReadGuard" if kind.starts_with("std::") => field("data"),
        "MaybeDangling" | "ManuallyDrop" => field("value").or(field("__0")),
        "NonNull" | "Unique" => field("pointer"),
        "PathBuf" | "Path" | "OsString" | "OsStr" => field("inner"),
        "Map" if kind.starts_with("serde_json::") => field("map"),
        "Number" if kind.starts_with("serde_json::") => field("n"),
        n if n.starts_with("Atomic") => field("v").or(field("inner")),
        // Between an atomic and its number.
        n if n.strip_prefix("Align").is_some_and(|n| n.parse::<u8>().is_ok()) && all.len() == 1 => all.first(),
        _ => None,
    };
    if let Some(i) = inner {
        let value = at(i, parts, deep, many);
        if name.ends_with("Guard") {
            let value = value.trim_start_matches('&');
            let held = ["Mutex(", "RwLock("].iter().find_map(|p| value.strip_prefix(p)?.strip_suffix(')'));
            return format!("{name}({})", held.unwrap_or(value));
        }
        if name == "Number" {
            let plain = ["PosInt(", "NegInt(", "Float("].iter().find_map(|p| value.strip_prefix(p)?.strip_suffix(')'));
            return plain.unwrap_or(value.trim_matches('"')).to_owned();
        }
        return if matches!(
            name,
            "Map"
                | "Atomic"
                | "Align1"
                | "Align2"
                | "Align4"
                | "Align8"
                | "Align16"
                | "UnsafeCell"
                | "MaybeDangling"
                | "NonNull"
                | "Unique"
                | "PathBuf"
                | "Path"
                | "OsString"
                | "OsStr"
        ) {
            value
        } else {
            format!("{name}({value})")
        };
    }
    // The chosen variant of an enum is its only part, and has the type `Enum::Variant`.
    if let [one] = &all[..]
        && let (Some(n), Some(t)) = (one["name"].as_str(), one["type"].as_str())
        && t.strip_prefix(kind).is_some_and(|r| r.strip_prefix("::") == Some(n))
    {
        return at(one, parts, deep, many);
    }
    let fields: Vec<&Value> = all.iter().take(many).filter(|p| !p["type"].as_str().is_some_and(|t| t.contains("PhantomData"))).collect();
    let cut = if all.len() > many { ", …" } else { "" };
    if !fields.is_empty()
        && fields.iter().all(|p| p["name"].as_str().is_some_and(|n| n.strip_prefix("__").unwrap_or(n).parse::<u32>().is_ok()))
    {
        let items: Vec<String> = fields.iter().map(|p| at(p, parts, deep - 1, many)).collect();
        return format!("{}({}{cut})", if kind.starts_with('(') { "" } else { name }, items.join(", "));
    }
    if fields.is_empty() {
        return if text.is_empty() { name.to_owned() } else { text.to_owned() };
    }
    // What a closure holds by reference is called `_ref__name`.
    let called = |p: &Value| p["name"].as_str().unwrap_or("").trim_start_matches("_ref__").to_owned();
    let items: Vec<String> = fields.iter().map(|p| format!("{}: {}", called(p), at(p, parts, deep - 1, many))).collect();
    format!("{name} {{ {}{cut} }}", items.join(", "))
}

/// One step of `self.items[1].price`.
#[derive(Debug, PartialEq)]
enum Step<'a> {
    Field(&'a str),
    Index(usize),
    /// `len`, `is_empty`, `is_some` and the like.
    Ask(&'a str),
}

/// Calls after which the value is the same to someone who looks at it.
const PASSED: [&str; 14] = [
    "unwrap",
    "borrow",
    "borrow_mut",
    "as_ref",
    "as_mut",
    "as_str",
    "as_slice",
    "iter",
    "clone",
    "lock",
    "read",
    "write",
    "deref",
    "get_mut",
];

/// A variable and the way into it, starting at an offset, and where it ends.
fn path(text: &str, from: usize) -> Option<(&str, Vec<Step<'_>>, usize)> {
    let word = |i: usize| {
        // `$semadex1` is what a call gave.
        let start = i + usize::from(text[i..].starts_with('$'));
        let end = text[start..].find(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(text.len(), |n| start + n);
        (end > start).then(|| (&text[i..end], end))
    };
    let (base, mut end) = word(from)?;
    if base.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let mut steps = Vec::new();
    loop {
        let rest = &text[end..];
        if let Some(r) = rest.strip_prefix('.')
            && let Some((name, stop)) = word(end + 1)
        {
            if text[stop..].starts_with("()") && matches!(name, "len" | "is_empty" | "is_some" | "is_none" | "is_ok" | "is_err") {
                steps.push(Step::Ask(name));
                end = stop + 2;
            } else if text[stop..].starts_with("()") && PASSED.contains(&name) {
                // A lock gives no `Some` or `Ok` here.
                if name == "unwrap" && !["lock()", "read()", "write()"].iter().any(|l| text[..end].ends_with(l)) {
                    steps.push(Step::Field("0"));
                }
                end = stop + 2;
            } else if text[stop..].starts_with('(') || r.is_empty() {
                return None;
            } else {
                steps.push(Step::Field(name));
                end = stop;
            }
        } else if let Some(r) = rest.strip_prefix('[')
            && let Some((n, _)) = r.split_once(']')
            && let Ok(n) = n.trim().parse()
        {
            steps.push(Step::Index(n));
            end += rest.find(']')? + 1;
        } else {
            let whole = !(rest.starts_with("::") || rest.starts_with('('));
            return whole.then_some((base, steps, end));
        }
    }
}

/// `semadex_value3`: which entry of a map, and whether it is the value or the key.
fn entry_of(field: &str) -> Option<(usize, bool)> {
    let r = field.strip_prefix("semadex_")?;
    let (n, value) = r.strip_prefix("value").map(|n| (n, true)).or(r.strip_prefix("key").map(|n| (n, false)))?;
    Some((n.parse().ok()?, value))
}

/// Follows the steps from a variable. Pointers, boxes, locks and the only variant with data are passed through.
fn walk(start: Value, steps: &[Step], parts: &Parts) -> Option<Value> {
    let mut v = start;
    for s in steps {
        let mut left = 12;
        v = loop {
            let kind = v["type"].as_str().unwrap_or("").to_owned();
            let reference = v["variablesReference"].as_u64().unwrap_or(0);
            let text = v["value"].as_str().or(v["result"].as_str()).unwrap_or("");
            if let Step::Ask(what) = s
                && let Some(wanted) = ["some", "none", "ok", "err"].into_iter().find(|w| what.strip_prefix("is_") == Some(w))
            {
                let shown = at(&v, parts, 0, MANY).to_lowercase();
                if matches!(bare(&kind), "Option" | "Result") {
                    let is = shown.split(|c: char| !c.is_alphanumeric()).next() == Some(wanted);
                    break json!({"value": is.to_string(), "type": "bool", "variablesReference": 0});
                }
            } else if let Step::Ask(what) = s {
                let of_string = text.starts_with('"').then(|| serde_json::from_str::<String>(text).map(|s| s.len()).ok()).flatten();
                let of_list = text.split_once("size=").and_then(|(_, n)| n.split([')', ',', ' ']).next()?.parse().ok());
                let of_array = || kind.starts_with('[').then(|| kind.rsplit_once("; ")?.1.trim_end_matches(']').parse().ok()).flatten();
                let of_box = || kind.starts_with("alloc::boxed::Box<[").then(|| parts(reference, 100_000).len());
                if let Some(n) = of_string.or(of_list).or_else(of_array).or_else(of_box) {
                    let value = if *what == "len" { n.to_string() } else { (n == 0).to_string() };
                    break json!({"value": value, "type": if *what == "len" { "usize" } else { "bool" }, "variablesReference": 0});
                }
            }
            if reference == 0 || left == 0 {
                return None;
            }
            left -= 1;
            if let Step::Field(f) = s
                && let Some((i, value)) = entry_of(f)
                && text.contains("size=")
                && let map = bare(&kind).ends_with("Map")
                && (map || bare(&kind).ends_with("Set"))
            {
                let i = if map { 2 * i + usize::from(value) } else { i };
                let mut all = parts(reference, i + 1);
                break (i < all.len()).then(|| all.swap_remove(i))?;
            }
            let wanted = |p: &Value| {
                let n = p["name"].as_str().unwrap_or("");
                match s {
                    Step::Field(f) => n == *f || n.strip_prefix("__") == Some(f),
                    Step::Index(i) => {
                        (kind.starts_with('[') || kind.contains("Box<[") || text.contains("size="))
                            && n.trim_matches(['[', ']']).parse() == Ok(*i)
                    }
                    Step::Ask(_) => false,
                }
            };
            let many = if let Step::Index(i) = s { (i + 1).max(MANY) } else { 200 };
            let mut all = parts(reference, many);
            if let Some(i) = all.iter().position(wanted) {
                break all.swap_remove(i);
            }
            let guard = kind.starts_with("std::") && kind.contains("Guard<");
            let through = |p: &Value| matches!(p["name"].as_str(), Some("value" | "data" | "pointer")) || guard && p["name"] == "lock";
            let i = if all.len() == 1 { 0 } else { all.iter().position(through)? };
            v = all.swap_remove(i);
        };
    }
    Some(v)
}

/// The highest index written in an expression.
pub fn furthest(code: &str) -> Option<usize> {
    let of_map = |w: &str| entry_of(w).map(|(i, _)| 2 * i + 1);
    let entries = code.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter_map(of_map);
    code.split('[').skip(1).filter_map(|r| r.split_once(']')?.0.trim().parse().ok()).chain(entries).max()
}

/// Evaluates with help for what debuggers can't do: entries of a `Vec`, `len()`, and comparing strings.
/// `ask` is the debugger's own evaluation. Without `parts` it follows ways into variables by itself.
pub fn evaluate(code: &str, ask: &dyn Fn(&str) -> Result<Value, String>, parts: Option<&Parts>) -> Result<Value, String> {
    let code = code.trim();
    if code.starts_with('"') && serde_json::from_str::<String>(code).is_ok() {
        return Ok(json!({"value": code, "type": "&str", "variablesReference": 0}));
    }
    // GDB has the program make room for a string, and other threads run on meanwhile.
    let first = if code.contains('"') { Err(String::new()) } else { ask(code) };
    if first.is_ok() {
        return first;
    }
    // The whole thing is one way into a variable.
    let resolve = |from: usize| {
        let (base, steps, end) = path(code, from)?;
        let v = match parts {
            Some(parts) => walk(ask(base).ok()?, &steps, parts)?,
            None => ask(&code[from..end]).ok()?,
        };
        Some((v, end))
    };
    let stars = code.len() - code.trim_start_matches(['*', '&']).len();
    if let Some((mut v, end)) = resolve(stars)
        && end == code.len()
    {
        for _ in code[..stars].chars().filter(|c| *c == '*') {
            let within =
                v["variablesReference"].as_u64().filter(|r| *r > 0 && v["type"].as_str().is_some_and(|t| t.starts_with(['&', '*'])));
            let (Some(parts), Some(r)) = (parts, within) else { break };
            match &parts(r, 2)[..] {
                [one] => v = one.clone(),
                _ => break,
            }
        }
        return Ok(v);
    }
    // Parts of it are; plain ones are written into it.
    let (mut out, mut i, mut quoted, mut strings) = (String::new(), 0, false, false);
    while let Some(c) = code[i..].chars().next() {
        let starts = (c.is_alphabetic() || c == '_' || c == '$')
            && !code[..i].ends_with(|b: char| b.is_alphanumeric() || b == '_' || b == '.' || b == ':');
        if c == '"' {
            quoted = !quoted;
        }
        if !quoted
            && starts
            && let Some((v, end)) = resolve(i)
            && v["variablesReference"].as_u64().unwrap_or(0) == 0
        {
            let text = v["value"].as_str().or(v["result"].as_str()).unwrap_or("");
            strings |= text.starts_with('"');
            out.push_str(if v["type"] == json!("char") { text.split(' ').next().unwrap_or("") } else { text });
            i = end;
            continue;
        }
        out.push(c);
        i += c.len_utf8();
    }
    if strings && let Some(same) = compare(&out) {
        return Ok(json!({"value": same.to_string(), "type": "bool", "variablesReference": 0}));
    }
    match first {
        Err(why) if !why.is_empty() && out == code => Err(why),
        Err(why) => ask(&out).map_err(|e| if why.is_empty() { e } else { why }),
        ok => ok,
    }
}

/// `"a" == "b"`.
fn compare(text: &str) -> Option<bool> {
    let mut parts = serde_json::Deserializer::from_str(text).into_iter::<String>();
    let a = parts.next()?.ok()?;
    let rest = text[parts.byte_offset()..].trim_start();
    let equal = rest.starts_with("==");
    let b = rest.strip_prefix("==").or(rest.strip_prefix("!="))?;
    Some((a == serde_json::from_str::<String>(b.trim()).ok()?) == equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(name: &str, value: &str, kind: &str, reference: u64) -> Value {
        json!({"name": name, "value": value, "type": kind, "variablesReference": reference})
    }

    /// `cart`, as GDB shows it.
    fn parts(reference: u64, most: usize) -> Vec<Value> {
        let mut all = match reference {
            1 => vec![var("items", "Vec(size=2)", "alloc::vec::Vec<shop::Item, alloc::alloc::Global>", 2), var("id", "", "(u8, char)", 3)],
            2 => vec![var("[0]", "", "shop::Item", 4), var("[1]", "", "shop::Item", 5)],
            3 => vec![var("__0", "1", "u8", 0), var("__1", "233 '\\xe9'", "char", 0)],
            4 => vec![var("name", "\"pear\"", "alloc::string::String", 0), var("next", "", "core::option::Option<u8>", 6)],
            5 => vec![var("name", "\"fig\"", "alloc::string::String", 0), var("next", "", "core::option::Option<u8>", 7)],
            6 => vec![var("Some", "", "core::option::Option<u8>::Some", 8)],
            7 => vec![var("None", "", "core::option::Option<u8>::None", 0)],
            8 => vec![var("__0", "7", "u8", 0)],
            9 => vec![var("value", "", "shop::Cart", 1)],
            _ => Vec::new(),
        };
        all.truncate(most);
        all
    }

    fn ask(code: &str) -> Result<Value, String> {
        match code {
            "$semadex1" => Ok(var("", "", "core::option::Option<u8>", 6)),
            "cart" => Ok(var("", "0x1", "*mut shop::Cart", 9)),
            "2 > 1" => Ok(var("", "true", "bool", 0)),
            c => Err(format!("no {c}")),
        }
    }

    #[test]
    fn values_look_like_rust() {
        assert_eq!(
            render(&ask("cart").unwrap(), &parts),
            "&Cart { items: [Item { name: \"pear\", next: Some(7) }, Item { name: \"fig\", next: None }], id: (1, 'é') }"
        );
        assert_eq!(bare("core::option::Option<alloc::boxed::Box<u8>>::Some"), "Some");
        assert_eq!(render(&var("k", "shop::Kind::Eq", "shop::Kind", 0), &parts), "Eq");
        assert_eq!(bare("fn(u8) -> u8"), "fn(u8) -> u8");
    }

    #[test]
    fn functions_are_shown_without_types() {
        assert_eq!(without_generics("shop::run<fn() -> u8>::{closure#0}<u8>"), "shop::run::{closure#0}");
        assert_eq!(without_generics("<shop::Cart as Drop>::drop"), "<shop::Cart as Drop>::drop");
    }

    #[test]
    fn expressions_go_where_debuggers_do_not() {
        let e = |code: &str| evaluate(code, &ask, Some(&parts)).map(|v| render(&v, &parts));
        assert_eq!(e("cart.items[1].name").unwrap(), "\"fig\"");
        assert_eq!(e("cart.items.len()").unwrap(), "2");
        assert_eq!(e("cart.items.len() > 1").unwrap(), "true");
        assert_eq!(e("cart.items[0].next.unwrap()").unwrap(), "7");
        assert_eq!(e("cart.id.1").unwrap(), "'é'");
        assert_eq!(e("cart.items[0].name == \"pear\"").unwrap(), "true");
        assert_eq!(e("cart.items[0].name != \"pear\"").unwrap(), "false");
        assert_eq!(e("$semadex1.unwrap()").unwrap(), "7");
        assert_eq!(e("cart.nope").unwrap_err(), "no cart.nope");
        assert_eq!(e("other").unwrap_err(), "no other");
    }
}
