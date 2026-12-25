//! semadex: what is in the jars of a project besides classes, and the text in the classes.


use classfile::code::{CodeClass, Constant};
use classfile::signature::{parse_field_type, JType};
use classfile::ConstValue;
use decompiler::PoolUse;
use rayon::prelude::*;
use serde_json::{json, Value};

use super::{names, rows, Answer, Archive, Args, Pattern, Tools};

type Row = (String, Value);

/// Runs `f` on every archive side by side, and keeps their order.
fn collect(archives: &[Archive], f: impl Fn(&Archive) -> Vec<Row> + Sync) -> Vec<Row> {
    let lists: Vec<Vec<Row>> = archives.par_iter().map(&f).collect();
    lists.into_iter().flatten().collect()
}

/// The files of a jar or folder that aren't classes, by path.
fn files(archive: &Archive, wanted: &(dyn Fn(&str) -> bool + Sync)) -> Vec<String> {
    let mut out = Vec::new();
    if archive.path.is_dir() {
        let mut dirs = vec![archive.path.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => dirs.push(e.path()),
                    _ => {
                        let path = e.path();
                        let inner = path.strip_prefix(&archive.path).unwrap_or(&path);
                        out.push(inner.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
    } else if let Some(zip) = open(archive) {
        out.extend(
            zip.file_names()
                .filter(|n| !n.ends_with('/'))
                .map(str::to_owned),
        );
    }
    out.retain(|n| !n.ends_with(".class") && wanted(n));
    out.sort();
    out
}

fn open(archive: &Archive) -> Option<zip::ZipArchive<std::io::BufReader<std::fs::File>>> {
    let file = std::fs::File::open(&archive.path).ok()?;
    zip::ZipArchive::new(std::io::BufReader::new(file)).ok()
}

/// Larger files are data, not text.
const MAX_TEXT: usize = 8 << 20;

fn read(archive: &Archive, name: &str) -> Option<Vec<u8>> {
    if archive.path.is_dir() {
        return std::fs::read(archive.path.join(name)).ok();
    }
    // The container keeps the list of files, which takes longer to read than the file.
    let out = archive.container.read_resource(name)?;
    (out.len() <= MAX_TEXT).then_some(out)
}

fn text(archive: &Archive, name: &str) -> Option<String> {
    read(archive, name).and_then(|b| String::from_utf8(b).ok())
}

fn pattern(args: &mut Args) -> impl Fn(Option<&String>) -> Pattern {
    let ignore = args.flag("--ignore-case");
    move |p| Pattern::of(p.map_or("", String::as_str)).ignoring_case(ignore)
}

pub fn literals(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(
        args,
        "literals TEXT [--ignore-case] [--in LIBRARY]... [--jar JAR]... [--limit N]",
    );
    let limit = args.limit(50)?;
    let ignore = args.flag("--ignore-case");
    let archives = cx.archives(&mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let pattern = Pattern::literal(&wanted).ignoring_case(ignore);
    let found = collect(&archives, |a| {
        let mut out = Vec::new();
        let sure = if ignore { "" } else { wanted.as_str() };
        a.each_with(sure, &mut |c, _| {
            out.extend(strings(&c, &pattern).into_iter().map(|r| in_archive(r, a)))
        });
        let properties =
            |n: &str| n.ends_with(".properties") || (n.contains("/lang/") && n.ends_with(".json"));
        for name in files(a, &properties) {
            for l in text(a, &name)
                .unwrap_or_default()
                .lines()
                .filter(|l| pattern.matches(l))
            {
                let l = l.trim();
                let row = (format!("{name}: {l}"), json!({ "file": name, "text": l }));
                out.push(in_archive(row, a));
            }
        }
        out
    });
    Ok(rows(
        found,
        limit,
        format!("no library has the text `{wanted}`"),
    ))
}

fn in_archive((line, mut data): Row, a: &Archive) -> Row {
    data["archive"] = json!(a.name());
    (format!("{line}  [{}]", a.name()), data)
}

/// Where the code of a class has a text: its methods, and constant fields.
fn strings(c: &CodeClass, pattern: &Pattern) -> Vec<Row> {
    let of = |i: u16| match c.pool.get(i) {
        Some(Constant::Str(s)) => Some(String::from_utf16_lossy(s)),
        _ => None,
    };
    let any = (0..c.pool.entries.len() as u16)
        .filter_map(of)
        .any(|s| pattern.matches(&s));
    if !any {
        // A constant of a class that doesn't use it is no string entry of its own.
        let constant =
            |f: &classfile::code::CodeField| matches!(&f.constant_value, Some(ConstValue::Str(_)));
        if !c.fields.iter().any(constant) {
            return Vec::new();
        }
    }
    let mut out = Vec::new();
    let mut add = |symbol: String, s: &str| {
        let row = (
            format!("{symbol}: {s:?}"),
            json!({ "symbol": symbol, "text": s }),
        );
        if !out.contains(&row) {
            out.push(row);
        }
    };
    for f in &c.fields {
        if let Some(ConstValue::Str(s)) = &f.constant_value {
            if pattern.matches(s) {
                add(format!("{}#{}", names::dotted(&c.name), f.name), s);
            }
        }
    }
    for m in &c.methods {
        let Some(code) = &m.code else { continue };
        for (what, i) in decompiler::pool_uses(&code.bytecode) {
            let texts: Vec<String> = match what {
                PoolUse::Constant => of(i).into_iter().collect(),
                // Text joined with values is an argument of the call that joins it.
                PoolUse::Dynamic => {
                    let bootstrap = c
                        .pool
                        .dynamic(i)
                        .and_then(|d| c.bootstrap_methods.get(d.0 as usize));
                    let args = bootstrap
                        .map(|b| b.arguments.as_slice())
                        .unwrap_or_default();
                    args.iter()
                        .filter_map(|i| of(*i))
                        .map(|s| s.replace('\u{1}', "{}"))
                        .collect()
                }
                _ => Vec::new(),
            };
            for s in texts.iter().filter(|s| pattern.matches(s)) {
                add(names::of_method(c, m), s);
            }
        }
    }
    out
}

pub fn resources(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(
        args,
        "resources [PATTERN] [--cat] [--ignore-case] [--in LIBRARY]... [--jar JAR]... [--limit N]",
    );
    let limit = args.limit(50)?;
    let cat = args.flag("--cat");
    let archives = pattern(&mut args);
    let make = archives;
    let archives = cx.archives(&mut args)?;
    let rest = args.done(0, 1)?;
    let p = make(rest.first());
    let bare = rest.first().is_some_and(|p| !p.contains('/'));
    let wanted =
        |n: &str| p.matches(n) || (bare && n.rsplit('/').next().is_some_and(|f| p.matches(f)));
    let found: Vec<(usize, String)> = {
        let lists: Vec<Vec<String>> = archives.par_iter().map(|a| files(a, &wanted)).collect();
        let each = |(i, l): (usize, Vec<String>)| l.into_iter().map(move |n| (i, n));
        lists.into_iter().enumerate().flat_map(each).collect()
    };
    if let (true, [(i, name)]) = (cat, found.as_slice()) {
        let Some(t) = text(&archives[*i], name) else {
            anyhow::bail!("{name} is not text");
        };
        let data = json!({ "file": name, "archive": archives[*i].name(), "text": t });
        return Ok(Answer {
            ok: true,
            text: t.trim_end().to_owned(),
            data,
        });
    }
    let several = cat && found.len() > 1;
    let list = found
        .into_iter()
        .map(|(i, n)| in_archive((n.clone(), json!({ "file": n })), &archives[i]));
    let mut out = rows(
        list.collect(),
        limit,
        "no library has such a file".to_owned(),
    );
    if several {
        out.ok = false;
        out.text = format!(
            "--cat shows one file; name one of these, with --in where needed\n{}",
            out.text
        );
    }
    Ok(out)
}

pub fn manifest(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(
        args,
        "manifest [PATTERN] [--ignore-case] [--in LIBRARY]... [--jar JAR]... [--limit N]",
    );
    let limit = args.limit(100)?;
    let make = pattern(&mut args);
    let archives = cx.archives(&mut args)?;
    let p = make(args.done(0, 1)?.first());
    let found = collect(&archives, |a| {
        let text = text(a, "META-INF/MANIFEST.MF")
            .unwrap_or_default()
            .replace("\r\n", "\n");
        // A long value goes on in lines that start with a blank; what follows an empty line is
        // about single files of the jar.
        let main = text.replace("\n ", "");
        let main = main.split("\n\n").next().unwrap_or("").to_owned();
        let pairs = main.lines().filter_map(|l| l.split_once(": "));
        let kept = pairs.filter(|(k, v)| p.matches(k) || p.matches(v));
        kept.map(|(k, v)| in_archive((format!("{k}: {v}"), json!({ "name": k, "value": v })), a))
            .collect()
    });
    Ok(rows(
        found,
        limit,
        "no manifest has such an attribute".to_owned(),
    ))
}

pub fn services(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(
        args,
        "services [PATTERN] [--ignore-case] [--in LIBRARY]... [--jar JAR]... [--limit N]",
    );
    let limit = args.limit(100)?;
    let make = pattern(&mut args);
    let archives = cx.archives(&mut args)?;
    let p = make(args.done(0, 1)?.first());
    let found = collect(&archives, |a| {
        let mut out = Vec::new();
        let registered = |n: &str| {
            n.strip_prefix("META-INF/services/")
                .is_some_and(|n| !n.contains('/'))
        };
        for file in files(a, &registered) {
            let service = file.trim_start_matches("META-INF/services/").to_owned();
            for l in text(a, &file).unwrap_or_default().lines() {
                let provider = l.split('#').next().unwrap_or("").trim();
                if !provider.is_empty() && (p.matches(&service) || p.matches(provider)) {
                    let data = json!({ "service": service, "provider": provider });
                    out.push(in_archive((format!("{service}: {provider}"), data), a));
                }
            }
        }
        out
    });
    Ok(rows(
        found,
        limit,
        "no library registers such a service in META-INF/services".to_owned(),
    ))
}

pub fn modules(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(
        args,
        "modules [PATTERN] [--ignore-case] [--in LIBRARY]... [--jar JAR]... [--limit N]",
    );
    let limit = args.limit(20)?;
    let make = pattern(&mut args);
    let archives = cx.archives(&mut args)?;
    let p = make(args.done(0, 1)?.first());
    let found = collect(&archives, |a| {
        let mut out = Vec::new();
        for m in a.container.modules().into_iter().filter(|m| !m.automatic) {
            let name = |n: &str| names::dotted(n);
            let to = |list: &[(String, Vec<String>)], word: &str| -> Vec<String> {
                let one = |(what, targets): &(String, Vec<String>)| match targets.is_empty() {
                    true => name(what),
                    false => {
                        let targets: Vec<String> = targets.iter().map(|t| name(t)).collect();
                        format!("{} {word} {}", name(what), targets.join(", "))
                    }
                };
                list.iter().map(one).collect()
            };
            let mut requires: Vec<String> = Vec::new();
            for (n, transitive) in &m.requires {
                requires.push(if *transitive {
                    format!("transitive {n}")
                } else {
                    n.clone()
                });
            }
            requires.extend(m.static_requires.iter().map(|n| format!("static {n}")));
            let uses: Vec<String> = m.uses.iter().map(|n| name(n)).collect();
            let parts = [
                ("requires", requires),
                ("exports", to(&m.exports, "to")),
                ("opens", to(&m.opens, "to")),
                ("uses", uses),
                ("provides", to(&m.provides, "with")),
            ];
            let all = std::iter::once(&m.name).chain(parts.iter().flat_map(|(_, l)| l));
            if !all.into_iter().any(|t| p.matches(t)) {
                continue;
            }
            let (line, mut data) =
                in_archive((format!("module {}", m.name), json!({ "name": m.name })), a);
            let mut text = line;
            for (word, list) in &parts {
                for l in list {
                    text += &format!("\n  {word} {l}");
                }
                if !list.is_empty() {
                    data[*word] = json!(list);
                }
            }
            out.push((text, data));
        }
        out
    });
    Ok(rows(found, limit, "no library is such a module".to_owned()))
}

/// The class a descriptor names, for those who only want classes.
pub fn class_of(desc: &str) -> Option<String> {
    match parse_field_type(desc)? {
        JType::Class { name, .. } => Some(name),
        _ => None,
    }
}
