//! semadex: the JDK release an API came with, from the signatures the JDK keeps of older releases.

use std::path::PathBuf;

use anyhow::Context;
use classfile::{access, ClassContainer, ClassFile, CtSymContainer, JImageContainer};
use serde_json::{json, Value};

use super::{names, rows, Answer, Args, Tools};

const USAGE: &str = "since TYPE[#member[(parameters)]] [--jdk FOLDER]";

/// The class of one release after the other, oldest first.
fn history(cx: &Tools, args: &mut Args) -> anyhow::Result<Vec<(u32, Box<dyn ClassContainer>)>> {
    let home = match args.values("--jdk").pop() {
        Some(h) => cx.cwd.join(h),
        None => jdk_home(cx)?,
    };
    let release = std::fs::read_to_string(home.join("release"))
        .ok()
        .and_then(|t| {
            let line = t.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?;
            line.trim_matches('"')
                .split(['.', '-', '+'])
                .next()?
                .parse::<u32>()
                .ok()
        })
        .with_context(|| format!("{} is not a JDK of version 9 or newer", home.display()))?;
    let symbols = home.join("lib/ct.sym");
    let mut out: Vec<(u32, Box<dyn ClassContainer>)> = Vec::new();
    for r in
        (6..release).filter(|r| symbols.is_file() && CtSymContainer::supports_release(&symbols, *r))
    {
        out.push((r, Box::new(CtSymContainer::new(symbols.clone(), r))));
    }
    let image = JImageContainer::open(home.join("lib/modules"));
    let image = image.with_context(|| format!("{} has no lib/modules", home.display()))?;
    out.push((release, Box::new(image)));
    Ok(out)
}

fn jdk_home(cx: &Tools) -> anyhow::Result<PathBuf> {
    let class_paths = cx.snap.analysis.class_paths()?;
    let jdk =
        (0..class_paths.container_count() as u32).filter(|i| class_paths.is_jdk_container(*i));
    let of_project = jdk
        .filter_map(|i| class_paths.container_path_at(i))
        .filter_map(|p| p.parent()?.parent())
        .find(|h| h.join("lib/modules").is_file())
        .map(PathBuf::from);
    of_project
        .or_else(|| std::env::var_os("JAVA_HOME").map(PathBuf::from))
        .context("no JDK found; name one with --jdk")
}

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let releases = history(cx, &mut args)?;
    let wanted = args.done(1, 1)?.remove(0);
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (wanted.as_str(), None),
    };
    let (member, params) = match member.and_then(|m| m.split_once('(')) {
        Some((m, p)) => (Some(m), Some(format!("({p}"))),
        None => (member, None),
    };
    let first = releases[0].0;
    // A nested class has a `$` in its file name, which one doesn't write.
    let candidates = |ty: &str| {
        let mut parts: Vec<&str> = ty.split('.').collect();
        let mut nested = String::new();
        let mut out = Vec::new();
        while let Some(last) = parts.pop() {
            let name = format!("{last}{nested}");
            out.push(match parts.is_empty() {
                true => name.clone(),
                false => format!("{}/{name}", parts.join("/")),
            });
            nested = format!("${name}");
        }
        out
    };
    let names_to_try = candidates(ty);
    let load = |c: &dyn ClassContainer, name: &str| -> Option<ClassFile> {
        classfile::parse_class(&c.read_class(name)?).ok()
    };
    let known = names_to_try.iter().find(|n| {
        releases
            .iter()
            .rev()
            .any(|(_, c)| c.read_class(n).is_some())
    });
    let Some(name) = known else {
        return Ok(rows(
            Vec::new(),
            1,
            format!("the JDK has no type `{ty}`; give its full name"),
        ));
    };
    // Per release what of the API is there, and whether it is deprecated.
    let mut seen: Vec<(String, Vec<(u32, bool)>)> = Vec::new();
    let mut note = |symbol: String, release: u32, deprecated: bool| match seen
        .iter_mut()
        .find(|(s, _)| *s == symbol)
    {
        Some((_, l)) => l.push((release, deprecated)),
        None => seen.push((symbol, vec![(release, deprecated)])),
    };
    for (release, c) in &releases {
        let Some(class) = load(c.as_ref(), name) else {
            continue;
        };
        let Some(member) = member else {
            note(names::dotted(name), *release, class.deprecated);
            continue;
        };
        // An inherited member counts from the release the type has it in, wherever it is declared.
        let mut queue = vec![class];
        let mut done: Vec<String> = Vec::new();
        while let Some(class) = queue.pop() {
            let simple = class.name.rsplit(['/', '$']).next().unwrap_or("");
            let visible = |a: u16| {
                a & (access::PUBLIC | access::PROTECTED) != 0 && a & access::SYNTHETIC == 0
            };
            for m in class.methods.iter().filter(|m| visible(m.access)) {
                let own = m.name == member
                    || (m.name == "<init>" && member == simple && class.name == *name);
                let list = names::params(&m.descriptor);
                let same = params
                    .as_ref()
                    .is_none_or(|p| simple_types(p) == simple_types(&list));
                if own && same {
                    let shown = if m.name == "<init>" { simple } else { member };
                    note(
                        format!("{}#{shown}{list}", names::dotted(name)),
                        *release,
                        m.deprecated,
                    );
                }
            }
            for f in class
                .fields
                .iter()
                .filter(|f| visible(f.access) && f.name == member && params.is_none())
            {
                note(
                    format!("{}#{}", names::dotted(name), f.name),
                    *release,
                    f.deprecated,
                );
            }
            done.push(class.name.clone());
            for s in class
                .super_name
                .iter()
                .chain(&class.interfaces)
                .filter(|s| !done.contains(s))
            {
                queue.extend(load(c.as_ref(), s));
            }
        }
    }
    let last = releases.last().map_or(0, |r| r.0);
    let mut list: Vec<(String, Value)> = Vec::new();
    for (symbol, there) in seen {
        let since = there[0].0;
        let mut text = format!("{symbol}  since {since}");
        let mut data = json!({ "symbol": symbol, "since": since });
        if since == first {
            text += " or earlier";
            data["orEarlier"] = json!(true);
        }
        // The deprecation that still holds, not one that was taken back.
        let end = there.last().expect("noted at least once");
        if end.1 {
            let run = there
                .iter()
                .rev()
                .take_while(|(_, d)| *d)
                .last()
                .map_or(end.0, |r| r.0);
            text += &format!(
                ", deprecated in {run}{}",
                if run == first { " or earlier" } else { "" }
            );
            data["deprecated"] = json!(run);
        }
        if end.0 != last {
            let gone = releases
                .iter()
                .map(|r| r.0)
                .find(|r| *r > end.0)
                .unwrap_or(last);
            text += &format!(", removed in {gone}");
            data["removed"] = json!(gone);
        }
        list.push((text, data));
    }
    let none = format!(
        "`{}` has no public member `{}`",
        names::dotted(name),
        member.unwrap_or("")
    );
    Ok(rows(list, usize::MAX, none))
}

/// `(java.lang.String, int)` and `(String,int)` alike.
fn simple_types(list: &str) -> Vec<String> {
    let inner = list.trim().trim_start_matches('(').trim_end_matches(')');
    let one = |t: &str| t.trim().rsplit('.').next().unwrap_or("").to_owned();
    inner
        .split(',')
        .map(one)
        .filter(|t| !t.is_empty())
        .collect()
}
