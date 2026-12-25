//! semadex: the JDK release an API came with, from the signatures the JDK keeps of older releases.
//! With `--history` it is the version of a library, from its jars.

use std::path::{Path, PathBuf};

use anyhow::Context;
use classfile::{access, ClassContainer, ClassFile, CtSymContainer, JImageContainer, JarContainer};
use serde_json::{json, Value};

use super::{names, rows, Answer, Args, Tools};

const USAGE: &str = "since TYPE[#member[(parameters)]] [--jdk FOLDER] [--history JAR]...; the jars of a library from old to new, or a folder of them, or group:artifact:version";

/// The classes of one release, and its name.
type Release = (String, Box<dyn ClassContainer>);

/// Versions of a library, oldest first. A folder is read in the order of its versions.
fn versions(cx: &Tools, given: &[String]) -> anyhow::Result<Vec<Release>> {
    let mut out: Vec<Release> = Vec::new();
    for g in given {
        let mut jars = cx.find(g)?;
        if let [folder] = &jars[..] {
            if folder.is_dir() {
                jars = cx.find(&format!("{}/*.jar", folder.display()))?;
                jars.retain(|j| !label(j).ends_with("sources") && !label(j).ends_with("javadoc"));
                jars.sort_by_cached_key(|j| parts(&label(j)));
            }
        }
        for jar in jars {
            anyhow::ensure!(jar.is_file(), "no such jar: {}", jar.display());
            out.push((label(&jar), Box::new(JarContainer::new(jar))));
        }
    }
    Ok(out)
}

/// `2.8.6` of `gson-2.8.6.jar`.
fn label(jar: &Path) -> String {
    let name = jar.file_stem().unwrap_or_default().to_string_lossy();
    let digit = |(i, c): &(usize, char)| {
        *c == '-' && name[i + 1..].starts_with(|c: char| c.is_ascii_digit())
    };
    let at = name.char_indices().find(digit);
    at.map_or(name.to_string(), |(i, _)| name[i + 1..].to_owned())
}

/// To compare versions: numbers by value, and `2.0-rc1` before `2.0`.
fn parts(version: &str) -> Vec<(i64, String)> {
    let words = version.split(['.', '-', '_', '+']);
    let one = |w: &str| match w.parse::<i64>() {
        Ok(n) => (n + 1, String::new()),
        Err(_) => (-1, w.to_lowercase()),
    };
    words.map(one).chain([(0, String::new())]).collect()
}

/// The class of one release after the other, oldest first.
fn history(cx: &Tools, args: &mut Args) -> anyhow::Result<Vec<Release>> {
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
    let mut out: Vec<Release> = Vec::new();
    for r in
        (6..release).filter(|r| symbols.is_file() && CtSymContainer::supports_release(&symbols, *r))
    {
        out.push((
            r.to_string(),
            Box::new(CtSymContainer::new(symbols.clone(), r)),
        ));
    }
    let image = JImageContainer::open(home.join("lib/modules"));
    let image = image.with_context(|| format!("{} has no lib/modules", home.display()))?;
    out.push((release.to_string(), Box::new(image)));
    Ok(out)
}

pub fn jdk_home(cx: &Tools) -> anyhow::Result<PathBuf> {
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
    let given = args.values("--history");
    let releases = match given.is_empty() {
        true => history(cx, &mut args)?,
        false => versions(cx, &given)?,
    };
    // The number of a JDK, the text of a version.
    let shown = |i: usize| match given.is_empty() {
        true => json!(releases[i].0.parse::<u32>().unwrap_or(0)),
        false => json!(releases[i].0),
    };
    let wanted = args.done(1, 1)?.remove(0);
    let (ty, member) = match wanted.split_once('#') {
        Some((t, m)) => (t, Some(m)),
        None => (wanted.as_str(), None),
    };
    let (member, params) = match member.and_then(|m| m.split_once('(')) {
        Some((m, p)) => (Some(m), Some(format!("({p}"))),
        None => (member, None),
    };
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
            format!(
                "{} no type `{ty}`; give its full name",
                if given.is_empty() {
                    "the JDK has"
                } else {
                    "these jars have"
                }
            ),
        ));
    };
    // Per release what of the API is there, and whether it is deprecated.
    let mut seen: Vec<(String, Vec<(usize, bool)>)> = Vec::new();
    let mut note = |symbol: String, release: usize, deprecated: bool| match seen
        .iter_mut()
        .find(|(s, _)| *s == symbol)
    {
        Some((_, l)) => l.push((release, deprecated)),
        None => seen.push((symbol, vec![(release, deprecated)])),
    };
    for (release, (_, c)) in releases.iter().enumerate() {
        let Some(class) = load(c.as_ref(), name) else {
            continue;
        };
        let Some(member) = member else {
            note(names::dotted(name), release, class.deprecated);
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
                        release,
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
                    release,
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
    let last = releases.len() - 1;
    let mut list: Vec<(String, Value)> = Vec::new();
    for (symbol, there) in seen {
        let since = there[0].0;
        let mut text = format!("{symbol}  since {}", releases[since].0);
        let mut data = json!({ "symbol": symbol, "since": shown(since) });
        if since == 0 {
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
                ", deprecated in {}{}",
                releases[run].0,
                if run == 0 { " or earlier" } else { "" }
            );
            data["deprecated"] = shown(run);
        }
        if end.0 != last {
            let gone = end.0 + 1;
            text += &format!(", removed in {}", releases[gone].0);
            data["removed"] = shown(gone);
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
