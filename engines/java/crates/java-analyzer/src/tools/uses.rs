//! semadex: which code inside the libraries uses a type or member, exact, from their class files.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use classfile::code::CodeClass;
use decompiler::PoolUse;
use rayon::prelude::*;
use serde_json::{json, Value};

use super::{names, rows, Answer, Archive, Args, Tools};

const USAGE: &str =
    "library-uses TYPE[#member] [--in LIBRARY]... [--jar JAR]... [--limit N]; TYPE is a full name";

/// A method that uses it, or a subtype.
struct Use {
    how: &'static str,
    symbol: String,
    archive: PathBuf,
    class: String,
    method: String,
    /// Of the overload that it calls.
    parameters: usize,
}

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let limit = args.limit(50)?;
    let archives = cx.archives(&mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let row = |u: Use| {
        let archive = u
            .archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let data = json!({ "use": u.how, "symbol": u.symbol, "archive": archive });
        (format!("{}  {}  [{archive}]", u.how, u.symbol), data)
    };
    let found = find(cx, &archives, &wanted)?.into_iter().map(row).collect();
    Ok(rows(found, limit, none(&wanted)))
}

fn none(wanted: &str) -> String {
    format!("no library uses `{wanted}`; TYPE has to be a full name")
}

/// Code of the libraries that shows how something is used, the best first.
pub fn samples(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let usage = "samples TYPE[#member] [--in LIBRARY]... [--context LINES] [--limit N]; TYPE is a full name";
    let mut args = Args::new(args, usage);
    let limit = args.limit(3)?;
    let context: usize = match args.values("--context").pop() {
        Some(n) => n.parse()?,
        None => 4,
    };
    let archives = cx.archives(&mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let mut found = find(cx, &archives, &wanted)?;
    found.retain(|u| matches!(u.how, "call" | "new" | "read" | "write"));
    let total = found.len();
    // Real code before tests, sources before what has to be decompiled, and full overloads first.
    let mut with_sources: HashMap<PathBuf, bool> = HashMap::new();
    found.sort_by_cached_key(|u| {
        let test = u.class.contains("Test") || u.class.contains("/test/");
        let sources = with_sources
            .entry(u.archive.clone())
            .or_insert_with(|| project_model::local_sources(&u.archive).is_some());
        (test, !*sources, usize::MAX - u.parameters, u.symbol.clone())
    });
    let class_paths = cx.snap.analysis.class_paths()?;
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, m.split('(').next().unwrap_or(m)),
        None => (wanted.as_str(), ""),
    };
    let simple = ty.rsplit('.').next().unwrap_or(ty);
    let word = if member.is_empty() { simple } else { member };
    let mut shown: Vec<(String, Value)> = Vec::new();
    let mut classes: HashSet<String> = HashSet::new();
    for u in &found {
        if shown.len() == limit {
            break;
        }
        // One from each class shows more than several from one.
        let outer = u.class.split('$').next().unwrap_or(&u.class).to_owned();
        if classes.contains(&outer) {
            continue;
        }
        let container = (0..class_paths.container_count() as u32)
            .find(|i| class_paths.container_path_at(*i) == Some(&u.archive));
        let file = cx
            .snap
            .libraries
            .materialize(&cx.snap.analysis, &u.class, container, true)?;
        let Some(file) = file else { continue };
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let Some(at) = call_line(&lines, &u.method, word) else {
            continue;
        };
        classes.insert(outer);
        let (from, to) = (
            at.saturating_sub(context),
            (at + context + 1).min(lines.len()),
        );
        let part = &lines[from..to];
        let indent = part.iter().filter(|l| !l.trim().is_empty());
        let indent = indent
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);
        let mut code = String::new();
        for (i, l) in part.iter().enumerate() {
            let mark = if from + i == at { '>' } else { ' ' };
            code += &format!(
                "{mark} {:>5}  {}\n",
                from + i + 1,
                l.get(indent..).unwrap_or("")
            );
        }
        let archive = u.archive.file_name().unwrap_or_default().to_string_lossy();
        let head = format!("{}  [{archive}]\n{}:{}", u.symbol, file.display(), at + 1);
        let data = json!({ "symbol": u.symbol, "archive": archive, "file": file, "line": at + 1, "code": part.join("\n") });
        shown.push((format!("{head}\n{code}"), data));
    }
    let count = shown.len();
    let mut answer = rows(shown, usize::MAX, none(&wanted));
    if count > 0 {
        answer.text +=
            &format!("{count} of {total} uses in libraries; `library-uses` lists them all");
    }
    answer.data["total"] = json!(total);
    Ok(answer)
}

/// The first line behind the head of a method that has the word as code.
fn call_line(lines: &[&str], method: &str, word: &str) -> Option<usize> {
    let has = |line: &str, word: &str| {
        let part = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let mut hits = line.match_indices(word);
        hits.any(|(i, _)| !line[..i].ends_with(part) && !line[i + word.len()..].starts_with(part))
    };
    let code = |line: &str| {
        let line = line.trim_start();
        let words = ["import ", "package ", "*", "//", "/*"];
        !words.iter().any(|w| line.starts_with(w))
    };
    // A lambda's method is named after the one around it, as `lambda$load$0`.
    let method = method
        .trim_start_matches("lambda$")
        .split('$')
        .next()
        .unwrap_or(method);
    let head = (lines.iter()).position(|l| code(l) && has(l, method) && l.contains('('));
    let start = head.unwrap_or(0);
    let call = |from: usize| {
        let mut rest = lines.iter().enumerate().skip(from);
        rest.find(|(_, l)| code(l) && has(l, word)).map(|(i, _)| i)
    };
    // The head itself can have the word as its own name.
    call(start + usize::from(head.is_some())).or_else(|| call(0))
}

/// `archives` is where to look.
fn find(cx: &Tools, archives: &[Archive], wanted: &str) -> anyhow::Result<Vec<Use>> {
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (wanted, None),
    };
    let (member, params) = match member.and_then(|m| m.split_once('(')) {
        Some((m, p)) => (Some(m), Some(format!("({p}"))),
        None => (member, None),
    };
    // A call through a subtype names the subtype, so those count as well.
    let class_paths = cx.snap.analysis.class_paths()?;
    let mut owners: HashSet<String> = HashSet::from([ty.to_owned()]);
    if member.is_some() {
        for p in 0..class_paths.platform_count() as u32 {
            let view = class_paths.view(p);
            let known = view
                .summaries()
                .iter()
                .find(|s| names::dotted(&s.name) == ty);
            let mut queue: Vec<String> = known.map(|s| s.name.to_string()).into_iter().collect();
            while let Some(n) = queue.pop() {
                for s in view.direct_subtypes(&n) {
                    if owners.insert(names::dotted(&s.name)) {
                        queue.push(s.name.to_string());
                    }
                }
            }
        }
    }
    let simple = ty.rsplit('.').next().unwrap_or(ty);
    let hit = |c: &CodeClass, what: PoolUse, i: u16| -> Option<&'static str> {
        let word = match what {
            PoolUse::Constant | PoolUse::Type => "type",
            PoolUse::New => "new",
            PoolUse::Read => "read",
            PoolUse::Write => "write",
            PoolUse::Call => "call",
            PoolUse::Dynamic => "reference",
        };
        let is_member = |m: &classfile::code::MemberRef| {
            if !owners.contains(&names::dotted(&m.owner)) {
                return false;
            }
            let Some(member) = member else { return false };
            let named = m.name == member || (m.name == "<init>" && member == simple);
            let list = || names::params(&m.descriptor);
            named
                && params
                    .as_ref()
                    .is_none_or(|p| list().replace(' ', "") == p.replace(' ', ""))
        };
        match what {
            PoolUse::Constant | PoolUse::Type | PoolUse::New => {
                let class = c.pool.class_name(i)?;
                (member.is_none() && names::dotted(class.trim_start_matches(['[', 'L'])) == ty)
                    .then_some(word)
            }
            // A lambda or method reference names the method among its arguments.
            PoolUse::Dynamic => {
                let (at, ..) = c.pool.dynamic(i)?;
                let list = &c.bootstrap_methods.get(at as usize)?.arguments;
                let handles = list.iter().filter_map(|i| c.pool.method_handle(*i));
                handles
                    .into_iter()
                    .any(|h| is_member(&h.member))
                    .then_some(word)
            }
            _ => {
                let m = c.pool.member(i)?;
                match member {
                    None => (names::dotted(&m.owner) == ty).then_some(word),
                    Some(_) => is_member(&m).then_some(word),
                }
            }
        }
    };
    let lists: Vec<Vec<_>> = archives
        .par_iter()
        .map(|a| {
            let mut out = Vec::new();
            // A constructor's name is not in the class files, its type's is.
            let text = member.filter(|m| *m != simple).unwrap_or(simple);
            a.each_with(text, &mut |c, _| {
                // The type's own code is no use of it.
                if names::dotted(&c.name) == ty
                    || names::dotted(&c.name).starts_with(&format!("{ty}."))
                {
                    return;
                }
                let supers = c.super_name.iter().chain(&c.interfaces);
                if member.is_none() && supers.into_iter().any(|s| names::dotted(s) == ty) {
                    out.push(Use {
                        how: "subtype",
                        symbol: names::dotted(&c.name),
                        archive: a.path.clone(),
                        class: c.name.clone(),
                        method: String::new(),
                        parameters: 0,
                    });
                }
                for m in &c.methods {
                    let Some(code) = &m.code else { continue };
                    let mut words: Vec<&'static str> = Vec::new();
                    let mut parameters = 0;
                    for (what, i) in decompiler::pool_uses(&code.bytecode) {
                        if let Some(w) = hit(&c, what, i).filter(|w| !words.contains(w)) {
                            words.push(w);
                            let list = c.pool.member(i).map(|m| names::params(&m.descriptor));
                            let count = list.map_or(0, |l| l.matches(',').count());
                            parameters = parameters.max(count);
                        }
                    }
                    for w in words {
                        out.push(Use {
                            how: w,
                            symbol: names::of_method(&c, m),
                            archive: a.path.clone(),
                            class: c.name.clone(),
                            method: m.name.clone(),
                            parameters,
                        });
                    }
                }
            });
            out
        })
        .collect();
    Ok(lists.into_iter().flatten().collect())
}
