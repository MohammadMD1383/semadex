//! A test for a function: where the module has its tests, with values for what the function takes, and a gap for what
//! it should give.

use crate::text;
use quote::ToTokens;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;

/// What the action needs to know of a function whose name was pointed at.
#[derive(Debug, PartialEq)]
pub struct Offer {
    pub name: String,
    /// What the test is called unless something else is asked for.
    pub test: String,
    /// Why there can be none.
    pub reason: Option<String>,
}

/// Text to put into a file.
#[derive(Debug, PartialEq)]
pub struct Added {
    /// Another file, if the tests of the module are there.
    pub file: Option<PathBuf>,
    pub at: usize,
    pub text: String,
}

/// The function, what it is a method of, and the module it stands in.
struct Found<'a> {
    signature: &'a syn::Signature,
    of: Option<&'a syn::ItemImpl>,
    /// Of the innermost module.
    items: &'a [syn::Item],
    /// Where that module ends, if it isn't the file.
    module: Option<&'a syn::ItemMod>,
    /// Modules around it that have a body in this file.
    path: Vec<String>,
}

fn start(content: &str, s: proc_macro2::Span) -> usize {
    place(content, s.start())
}

fn place(content: &str, p: proc_macro2::LineColumn) -> usize {
    let line: usize = content.split_inclusive('\n').take(p.line - 1).map(str::len).sum();
    line + content[line..].chars().take(p.column).map(char::len_utf8).sum::<usize>()
}

fn is_for_tests(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|a| {
        let text = a.to_token_stream().to_string().replace(' ', "");
        a.path().segments.last().is_some_and(|s| s.ident == "test") || text.starts_with("#[cfg(") && text.contains("test")
    })
}

fn find<'a>(
    content: &str,
    at: usize,
    items: &'a [syn::Item],
    module: Option<&'a syn::ItemMod>,
    path: &mut Vec<String>,
) -> Option<Found<'a>> {
    for i in items {
        match i {
            syn::Item::Fn(f) if start(content, f.sig.ident.span()) == at && !is_for_tests(&f.attrs) => {
                return Some(Found { signature: &f.sig, of: None, items, module, path: path.clone() });
            }
            syn::Item::Impl(x) => {
                for f in &x.items {
                    if let syn::ImplItem::Fn(f) = f
                        && start(content, f.sig.ident.span()) == at
                    {
                        return Some(Found { signature: &f.sig, of: Some(x), items, module, path: path.clone() });
                    }
                }
            }
            syn::Item::Mod(m) if !is_for_tests(&m.attrs) => {
                if let Some((_, inner)) = &m.content {
                    path.push(m.ident.to_string());
                    if let Some(f) = find(content, at, inner, Some(m), path) {
                        return Some(f);
                    }
                    path.pop();
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether there is something to test at a place, the name of a function.
pub fn offer(content: &str, at: usize, manifest: &str) -> Option<Offer> {
    let parsed = syn::parse_file(content).ok()?;
    let f = find(content, at, &parsed.items, None, &mut Vec::new())?;
    let name = f.signature.ident.to_string();
    if name == "main" && f.of.is_none() || is_for_tests(&parsed.attrs) {
        return None;
    }
    let reason = (f.signature.asyncness.is_some() && attribute(content, manifest, true).is_none())
        .then(|| "an `async fn` needs a runtime whose crate has a macro for tests, such as `tokio` with the feature `macros`".to_owned());
    Some(Offer { test: format!("test_{}", name.trim_start_matches("r#")), name, reason })
}

/// `#[test]`, or what the project has for tests that wait.
fn attribute(content: &str, manifest: &str, waits: bool) -> Option<String> {
    if !waits {
        return Some("#[test]".into());
    }
    let known = ["tokio", "async_std", "actix_rt", "smol_potat"];
    let one = |has: &dyn Fn(&str) -> bool| known.iter().find(|k| has(k)).map(|k| format!("#[{k}::test]"));
    one(&|k| content.contains(&format!("#[{k}::test"))).or_else(|| {
        one(&|k| {
            let k = k.replace('_', "-");
            manifest.lines().any(|l| l.trim_start().strip_prefix(&k).is_some_and(|r| r.trim_start().starts_with(['=', '.'])))
        })
    })
}

/// The name of a type without its arguments: `Cart` of `&shop::Cart<'a, T>`.
fn head(t: &syn::Type) -> Option<String> {
    match t {
        syn::Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        syn::Type::Reference(r) => head(&r.elem),
        syn::Type::Paren(p) => head(&p.elem),
        syn::Type::Group(g) => head(&g.elem),
        _ => None,
    }
}

/// A type as it can be written outside of the function: with `_` for its type parameters, and without lifetimes.
fn outside(t: &syn::Type, parameters: &Parameters, of: Option<&syn::Type>) -> String {
    fn go(tokens: proc_macro2::TokenStream, parameters: &Parameters, of: Option<&str>, out: &mut String) {
        let mut all = tokens.into_iter().peekable();
        while let Some(t) = all.next() {
            match t {
                proc_macro2::TokenTree::Group(g) => {
                    let (a, b) = match g.delimiter() {
                        proc_macro2::Delimiter::Parenthesis => ("(", ")"),
                        proc_macro2::Delimiter::Brace => ("{", "}"),
                        proc_macro2::Delimiter::Bracket => ("[", "]"),
                        proc_macro2::Delimiter::None => ("", ""),
                    };
                    out.push_str(a);
                    go(g.stream(), parameters, of, out);
                    out.push_str(b);
                }
                proc_macro2::TokenTree::Punct(p) if p.as_char() == '\'' => {
                    let name = all.next().map(|n| n.to_string()).unwrap_or_default();
                    if out.ends_with('&') {
                        if name == "static" {
                            out.push_str("'static ");
                        }
                    } else {
                        out.push_str(if name == "static" { "'static" } else { "'_" });
                    }
                }
                proc_macro2::TokenTree::Punct(p) => {
                    out.push(p.as_char());
                    if matches!(p.as_char(), ',' | '+' | ';') || p.as_char() == '>' && out.ends_with("->") {
                        out.push(' ');
                    }
                }
                proc_macro2::TokenTree::Ident(i) => {
                    let word = i.to_string();
                    if out.ends_with(text::is_name_char) {
                        out.push(' ');
                    }
                    match of {
                        Some(of) if word == "Self" => out.push_str(of),
                        _ => match parameters.iter().position(|p| p.0 == word) {
                            Some(n) => out.push_str(&type_for(n, parameters)),
                            None => out.push_str(&word),
                        },
                    }
                }
                proc_macro2::TokenTree::Literal(l) => out.push_str(&l.to_string()),
            }
        }
    }
    let of = of.map(|t| outside(t, parameters, None));
    let mut out = String::new();
    go(t.to_token_stream(), parameters, of.as_deref(), &mut out);
    out.trim().replace(" ,", ",")
}

/// A plain value of a type, if there is one.
fn plain(t: &syn::Type) -> Option<String> {
    let code = match t {
        syn::Type::Reference(r) => match (&*r.elem, r.mutability.is_some()) {
            (syn::Type::Path(p), false) if p.path.is_ident("str") => "\"\"".into(),
            (syn::Type::Path(_), false) if head(&r.elem).is_some_and(|h| ["Path", "OsStr", "Utf8Path"].contains(&&*h)) => {
                format!("{}::new(\"\")", head(&r.elem)?)
            }
            (syn::Type::Slice(_), false) => "&[]".into(),
            (inner, false) => format!("&{}", plain(inner)?),
            (inner, true) => format!("&mut {}", plain(inner)?),
        },
        syn::Type::Tuple(all) => {
            let parts: Option<Vec<String>> = all.elems.iter().map(plain).collect();
            let parts = parts?;
            if parts.len() == 1 { format!("({},)", parts[0]) } else { format!("({})", parts.join(", ")) }
        }
        syn::Type::Path(_) => match head(t)?.as_str() {
            "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" => "0".into(),
            "f32" | "f64" => "0.0".into(),
            "bool" => "false".into(),
            "char" => "'a'".into(),
            "String" => "String::new()".into(),
            h @ ("Vec" | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet" | "VecDeque" | "PathBuf" | "OsString") => format!("{h}::new()"),
            "Duration" => "Duration::ZERO".into(),
            h @ ("Rc" | "Arc" | "Box" | "Cell" | "RefCell" | "Mutex" | "RwLock") => {
                let syn::Type::Path(p) = t else { return None };
                let syn::PathArguments::AngleBracketed(a) = &p.path.segments.last()?.arguments else { return None };
                let Some(syn::GenericArgument::Type(inner)) = a.args.first() else { return None };
                format!("{h}::new({})", plain(inner)?)
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(code)
}

/// A type that there are only references to.
fn is_unsized(t: &syn::Type) -> bool {
    matches!(t, syn::Type::Slice(_) | syn::Type::TraitObject(_))
        || matches!(t, syn::Type::Path(_)) && head(t).is_some_and(|h| h.ends_with("Path") || h.ends_with("Str") || h == "str")
}

fn snake(name: &str) -> String {
    crate::moving::snake(name)
}

/// Lines that make what a function takes, and what stands between its brackets.
struct Taken {
    lines: Vec<String>,
    list: Vec<String>,
}

fn taken(s: &syn::Signature, parameters: &Parameters, of: Option<&syn::Type>, used: &mut Vec<String>) -> Taken {
    let mut out = Taken { lines: Vec::new(), list: Vec::new() };
    for (n, p) in s.inputs.iter().enumerate() {
        let syn::FnArg::Typed(p) = p else { continue };
        let mut name = match &*p.pat {
            syn::Pat::Ident(i) => i.ident.to_string().trim_start_matches('_').to_owned(),
            _ => format!("value{}", n + 1),
        };
        while used.contains(&name) {
            name.push('2');
        }
        used.push(name.clone());
        // A name for each, and the reference where it is passed on.
        let (sign, inner) = match &*p.ty {
            syn::Type::Reference(r) if !is_unsized(&r.elem) => (if r.mutability.is_some() { "&mut " } else { "&" }, &*r.elem),
            t => ("", t),
        };
        let is_changed = if sign == "&mut " { "mut " } else { "" };
        let bounds: Option<Vec<syn::TypeParamBound>> = match inner {
            syn::Type::ImplTrait(i) => Some(i.bounds.iter().cloned().collect()),
            t => head(t).and_then(|h| parameters.iter().find(|p| p.0 == h)).map(|p| p.1.clone()),
        };
        out.lines.push(match plain(inner).or_else(|| fitting(&bounds?, parameters, of)) {
            // What is in it can't be told from an empty one.
            Some(v)
                if v.ends_with("::new()") && !v.contains("<") && !matches!(&*v, "String::new()" | "PathBuf::new()" | "OsString::new()") =>
            {
                format!("let {is_changed}{name}: {} = {v};", outside(inner, parameters, of))
            }
            Some(v) => format!("let {is_changed}{name} = {v};"),
            None => {
                let shown = outside(inner, parameters, of);
                let told = shown.replace('"', "'").replace('{', "{{").replace('}', "}}");
                match inner {
                    // Its type can't be written.
                    syn::Type::ImplTrait(_) => format!("let {is_changed}{name} = todo!(\"{told}\");"),
                    _ if shown == "_" => format!("let {is_changed}{name} = todo!(\"a `{}`\");", inner.to_token_stream()),
                    _ => format!("let {is_changed}{name}: {shown} = todo!(\"{told}\");"),
                }
            }
        });
        out.list.push(format!("{sign}{name}"));
    }
    out
}

/// The names of type parameters, with what they have to be.
type Parameters = Vec<(String, Vec<syn::TypeParamBound>)>;

fn type_parameters(g: &syn::Generics) -> Parameters {
    let and_where = |name: &syn::Ident| -> Vec<syn::TypeParamBound> {
        let all = g.where_clause.iter().flat_map(|w| &w.predicates).filter_map(|p| match p {
            syn::WherePredicate::Type(t) if *name == t.bounded_ty.to_token_stream().to_string() => Some(&t.bounds),
            _ => None,
        });
        all.flatten().cloned().collect()
    };
    let types = g.type_params().map(|t| (t.ident.to_string(), t.bounds.iter().cloned().chain(and_where(&t.ident)).collect()));
    types.chain(g.const_params().map(|c| (c.ident.to_string(), Vec::new()))).collect()
}

/// A type that a type parameter can be.
fn type_for(n: usize, parameters: &Parameters) -> String {
    let rest: Parameters = parameters.iter().enumerate().filter(|(i, _)| *i != n).map(|(_, p)| p.clone()).collect();
    let value = fitting(&parameters[n].1, &rest, None).unwrap_or_default();
    match value.strip_suffix("::new()").and_then(|v| v.strip_prefix("Vec::")) {
        Some(of) => format!("Vec{of}"),
        None if value == "\"\"" => "&str".into(),
        None => "_".into(),
    }
}

/// A value for `impl AsRef<str>` or a `T` that has to be that.
fn fitting(bounds: &[syn::TypeParamBound], parameters: &Parameters, of: Option<&syn::Type>) -> Option<String> {
    let traits: Vec<&syn::PathSegment> = bounds
        .iter()
        .filter_map(|b| match b {
            syn::TypeParamBound::Trait(t) => t.path.segments.last(),
            _ => None,
        })
        .collect();
    let has = |name: &str| traits.iter().find(|t| t.ident == name);
    let arguments = |t: &syn::PathSegment| t.arguments.to_token_stream().to_string().replace(' ', "");
    let item = |t: &syn::PathSegment| match &t.arguments {
        syn::PathArguments::AngleBracketed(a) => a.args.iter().find_map(|a| match a {
            syn::GenericArgument::AssocType(a) if a.ident == "Item" => Some(outside(&a.ty, parameters, of)),
            _ => None,
        }),
        _ => None,
    };
    for t in ["Fn", "FnMut", "FnOnce"] {
        if let Some(syn::PathArguments::Parenthesized(a)) = has(t).map(|t| &t.arguments) {
            let gives = if matches!(a.output, syn::ReturnType::Default) { "{}" } else { "todo!()" };
            return Some(format!("|{}| {gives}", vec!["_"; a.inputs.len()].join(", ")));
        }
    }
    if let Some(t) = has("IntoIterator") {
        return Some(format!("Vec::<{}>::new()", item(t).unwrap_or("_".into())));
    }
    if let Some(t) = has("Iterator").or(has("DoubleEndedIterator")).or(has("ExactSizeIterator")) {
        return Some(format!("Vec::<{}>::new().into_iter()", item(t).unwrap_or("_".into())));
    }
    if has("Write").is_some() {
        return Some("Vec::<u8>::new()".into());
    }
    if has("Read").is_some() || has("BufRead").is_some() {
        return Some("std::io::empty()".into());
    }
    let is_text = |t: &&&syn::PathSegment| {
        ["<str>", "<String>", "<OsStr>", "<Path>", "<PathBuf>", "<[u8]>", "<OsString>"].iter().any(|a| arguments(t).ends_with(a))
    };
    if has("AsRef").filter(is_text).or(has("Into").filter(is_text)).is_some() || has("ToString").is_some() || has("Display").is_some() {
        return Some("\"\"".into());
    }
    None
}

/// What makes an object of the type of an `impl`: `new`, `default`, or a gap.
fn made(items: &[syn::Item], of: &syn::ItemImpl, name: &str, is_changed: bool, used: &mut Vec<String>) -> Vec<String> {
    let changed = if is_changed { "mut " } else { "" };
    let parameters = type_parameters(&of.generics);
    let own = head(&of.self_ty).unwrap_or_default();
    let same = |t: &syn::Type| head(t).as_deref() == Some(&own);
    for i in items {
        let syn::Item::Impl(x) = i else { continue };
        if x.trait_.is_some() || !same(&x.self_ty) {
            continue;
        }
        for f in &x.items {
            let syn::ImplItem::Fn(f) = f else { continue };
            let syn::ReturnType::Type(_, gives) = &f.sig.output else { continue };
            if f.sig.ident != "new"
                || f.sig.receiver().is_some()
                || f.sig.asyncness.is_some()
                || matches!(f.sig.safety, syn::Safety::Unsafe(_))
            {
                continue;
            }
            let end = match head(gives).as_deref() {
                Some("Self") => "",
                Some(h) if h == own => "",
                Some("Result" | "Option") => ".unwrap()",
                _ => continue,
            };
            let all: Parameters = parameters.iter().cloned().chain(type_parameters(&f.sig.generics)).collect();
            let t = taken(&f.sig, &all, Some(&of.self_ty), used);
            let mut lines = t.lines;
            lines.push(format!("let {changed}{name} = {own}::new({}){end};", t.list.join(", ")));
            return lines;
        }
    }
    let derives =
        |a: &[syn::Attribute]| a.iter().any(|a| a.path().is_ident("derive") && a.to_token_stream().to_string().contains("Default"));
    let is_default = items.iter().any(|i| match i {
        syn::Item::Struct(s) => s.ident == own && derives(&s.attrs),
        syn::Item::Enum(s) => s.ident == own && derives(&s.attrs),
        syn::Item::Impl(x) => {
            same(&x.self_ty) && x.trait_.as_ref().is_some_and(|(t, _)| t.segments.last().is_some_and(|s| s.ident == "Default"))
        }
        _ => false,
    });
    if is_default {
        return vec![format!("let {changed}{name} = {own}::default();")];
    }
    if items.iter().any(|i| matches!(i, syn::Item::Struct(s) if s.ident == own && matches!(s.fields, syn::Fields::Unit))) {
        return vec![format!("let {changed}{name} = {own};")];
    }
    let shown = outside(&of.self_ty, &parameters, None);
    vec![format!("let {changed}{name}: {shown} = todo!(\"{}\");", shown.replace('"', "'"))]
}

/// The test. Without `compares` it says only that something is to be checked, for results that can't be compared or shown.
pub fn plan(
    content: &str,
    at: usize,
    file: &Path,
    manifest: &str,
    asked: &str,
    compares: bool,
    read: impl Fn(&Path) -> Option<String>,
) -> Result<Added, String> {
    let parsed = syn::parse_file(content).map_err(|e| e.to_string())?;
    let f = find(content, at, &parsed.items, None, &mut Vec::new()).ok_or("the code has changed since this was offered")?;
    let s = f.signature;
    let mut used: Vec<String> = Vec::new();
    let mut parameters = type_parameters(&s.generics);
    let mut lines = Vec::new();
    let name = s.ident.to_string();
    let tests = f.items.iter().find_map(|i| match i {
        syn::Item::Mod(m) if is_for_tests(&m.attrs) => Some(m),
        _ => None,
    });
    // The file of `mod tests;`.
    let elsewhere = match tests {
        Some(m) if m.content.is_none() => {
            let dir = file.parent().unwrap_or(file);
            let is_root = matches!(file.file_stem().and_then(|s| s.to_str()), Some("lib" | "main" | "mod"));
            let mut own = if is_root { dir.to_owned() } else { file.with_extension("") };
            own.extend(&f.path);
            let all = [own.join(format!("{}.rs", m.ident)), own.join(m.ident.to_string()).join("mod.rs")];
            let found = all.into_iter().find_map(|p| Some((p.clone(), read(&p)?)));
            Some(found.ok_or_else(|| format!("the file of `mod {};` isn't there", m.ident))?)
        }
        _ => None,
    };
    let read_there = elsewhere.as_ref().map(|(_, t)| syn::parse_file(t)).transpose().map_err(|e| e.to_string())?;
    let there: &[syn::Item] = match (&read_there, tests) {
        (Some(f), _) => &f.items,
        (None, Some(m)) => m.content.as_ref().map_or(&[], |c| &c.1),
        _ => &[],
    };
    // Alone, so that no other `*` has the same names.
    let globs = |i: &syn::Item| match i {
        syn::Item::Use(u) => u.to_token_stream().to_string().replace(' ', "").matches("::*").count(),
        _ => 0,
    };
    let has_super = there.iter().any(|i| globs(i) == 1 && i.to_token_stream().to_string().replace(' ', "").contains("super::*"));
    let brings_all = tests.is_none() || has_super && there.iter().map(globs).sum::<usize>() == 1;
    if !brings_all {
        lines.push("use super::*;".into());
        lines.push(String::new());
    }

    let call = match f.of {
        Some(x) => {
            parameters.extend(type_parameters(&x.generics));
            let own = head(&x.self_ty).ok_or("it is a method of a type without a name")?;
            match s.receiver() {
                Some(r) => {
                    let object = match snake(&own) {
                        n if syn::parse_str::<syn::Ident>(&n).is_ok() => n,
                        n => format!("{n}_value"),
                    };
                    used.push(object.clone());
                    let is_changed = matches!(r.kind, syn::ReceiverKind::Reference(_, _, Some(_)));
                    lines.extend(made(f.items, x, &object, is_changed, &mut used));
                    format!("{object}.{name}")
                }
                None => format!("{own}::{name}"),
            }
        }
        None => name.clone(),
    };
    let t = taken(s, &parameters, f.of.map(|x| &*x.self_ty), &mut used);
    lines.extend(t.lines);
    let mut call = format!("{call}({})", t.list.join(", "));
    if s.asyncness.is_some() {
        call += ".await";
    }
    if matches!(s.safety, syn::Safety::Unsafe(_)) {
        call = format!("unsafe {{ {call} }}");
    }
    match &s.output {
        syn::ReturnType::Type(..) if compares => {
            lines.push(format!("assert_eq!({call}, todo!(\"what `{name}` gives here\"));"));
        }
        syn::ReturnType::Type(..) => {
            lines.push(format!("let _result = {call};"));
            lines.push(format!("todo!(\"check what `{name}` gives\");"));
        }
        syn::ReturnType::Default => {
            lines.push(format!("{call};"));
            lines.push(format!("todo!(\"check what `{name}` did\");"));
        }
    }

    let taken_names: Vec<String> =
        there.iter().filter_map(|i| if let syn::Item::Fn(f) = i { Some(f.sig.ident.to_string()) } else { None }).collect();
    let own = if asked.is_empty() { format!("test_{}", name.trim_start_matches("r#")) } else { asked.to_owned() };
    if syn::parse_str::<syn::Ident>(&own).is_err() {
        return Err(format!("`{own}` can't be the name of a function"));
    }
    if !asked.is_empty() && taken_names.contains(&own) {
        return Err(format!("there is a test `{own}` already"));
    }
    let test = std::iter::once(own.clone()).chain((2..).map(|n| format!("{own}_{n}"))).find(|n| !taken_names.contains(n)).unwrap_or(own);
    let mark = attribute(content, manifest, s.asyncness.is_some()).ok_or("there is no macro for tests that wait")?;
    let waits = if s.asyncness.is_some() { "async " } else { "" };
    let mut code = vec![mark, format!("{waits}fn {test}() {{")];
    code.extend(lines.into_iter().map(|l| if l.is_empty() { l } else { format!("    {l}") }));
    code.push("}".into());

    // As deep as the module that it goes into.
    let outer = f.path.len() * 4;
    // Four spaces, or what the file has.
    let unit: String = content
        .lines()
        .find(|l| l.starts_with([' ', '\t']) && !l.trim_start().starts_with('*') && !l.trim().is_empty())
        .map_or("    ".into(), |l| l[..l.len() - l.trim_start().len()].to_owned());
    let indented = |code: &[String], by: usize| -> String {
        let line = |l: &String| match l.trim_start() {
            "" => "\n".to_owned(),
            rest => format!("{}{rest}\n", unit.repeat((by + l.len() - rest.len()) / 4)),
        };
        code.iter().map(line).collect()
    };
    if let Some((file, text)) = elsewhere {
        let gap = if text.trim().is_empty() {
            ""
        } else if text.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        return Ok(Added { file: Some(file), at: text.len(), text: format!("{gap}{}", indented(&code, 0)) });
    }
    if let Some(m) = tests {
        let close = place(content, m.span().end()) - 1;
        let line = content[..close].rfind('\n').map_or(close, |i| i + 1);
        // `mod tests {}`
        let (at, before) = if content[line..close].trim().is_empty() { (line, "\n") } else { (close, "\n") };
        let gap = if there.is_empty() && at == line { "" } else { before };
        return Ok(Added { file: None, at, text: format!("{gap}{}", indented(&code, outer + 4)) });
    }
    let mut whole = vec!["#[cfg(test)]".to_owned(), "mod tests {".into(), "    use super::*;".into(), String::new()];
    whole.extend(code.iter().map(|l| if l.is_empty() { l.clone() } else { format!("    {l}") }));
    whole.push("}".into());
    let text = indented(&whole, outer);
    let at = match f.module {
        Some(m) => {
            let close = place(content, m.span().end()) - 1;
            content[..close].rfind('\n').map_or(close, |i| i + 1)
        }
        None => content.len(),
    };
    let gap = if content[..at].ends_with('\n') { "\n" } else { "\n\n" };
    Ok(Added { file: None, at, text: format!("{gap}{text}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(content: &str, name: &str, compares: bool) -> String {
        let at = content.find(&format!("fn {name}")).unwrap() + 3;
        let a = plan(content, at, Path::new("/a/src/lib.rs"), "tokio = \"1\"", "", compares, |_| None).unwrap();
        let mut text = content.to_owned();
        text.insert_str(a.at, &a.text);
        syn::parse_file(&text).unwrap();
        a.text
    }

    #[test]
    fn a_function_gets_the_first_test_of_its_file() {
        let code = "pub fn rate(price: u32, name: &str, all: &mut Vec<u8>, of: Item<'_>) -> u32 {\n    0\n}\n";
        assert_eq!(
            written(code, "rate", true),
            "\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn test_rate() {\n        let price = 0;\n        let name = \"\";\n        \
             let mut all: Vec<u8> = Vec::new();\n        let of: Item<'_> = todo!(\"Item<'_>\");\n        \
             assert_eq!(rate(price, name, &mut all, of), todo!(\"what `rate` gives here\"));\n    }\n}\n"
        );
        assert_eq!(offer(code, 0, ""), None);
        assert_eq!(offer(code, 7, "").unwrap().test, "test_rate");
    }

    #[test]
    fn it_is_indented_as_the_file_is() {
        let code = "fn a() {\n  b();\n}\n";
        assert!(written(code, "a", true).contains("\n  #[test]\n  fn test_a() {\n    a();\n"));
    }

    #[test]
    fn a_method_gets_an_object() {
        let code = "struct Cart<T> { of: Vec<T> }\nimpl<T: Clone> Cart<T> {\n    fn new(size: usize) -> Option<Self> { None }\n    fn put(&mut self, one: T) {}\n    async fn wait(self) -> u8 { 1 }\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn test_put() {}\n}\n";
        assert_eq!(
            written(code, "put", true),
            "\n    #[test]\n    fn test_put_2() {\n        use super::*;\n\n        let size = 0;\n        let mut cart = Cart::new(size).unwrap();\n        let one = todo!(\"a `T`\");\n        \
             cart.put(one);\n        todo!(\"check what `put` did\");\n    }\n"
        );
        let waits = written(code, "wait", false);
        assert!(
            waits.contains("#[tokio::test]\n    async fn test_wait() {") && waits.contains("let _result = cart.wait().await;"),
            "{waits}"
        );
        assert!(offer(code, code.find("wait").unwrap(), "").unwrap().reason.is_some());
        assert_eq!(offer(code, code.find("test_put").unwrap(), ""), None);
    }

    #[test]
    fn a_module_in_a_file_has_its_own_tests() {
        let code = "mod inner {\n    #[derive(Default)]\n    pub struct A;\n    impl A {\n        pub fn f(&self) {}\n    }\n}\n";
        assert_eq!(
            written(code, "f", true),
            "\n    #[cfg(test)]\n    mod tests {\n        use super::*;\n\n        #[test]\n        fn test_f() {\n            let a = A::default();\n            a.f();\n            \
             todo!(\"check what `f` did\");\n        }\n    }\n"
        );
    }
}
