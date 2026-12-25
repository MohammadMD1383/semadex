//! semadex: names in mapping files, such as those that turn Minecraft's `method_5773` into `tick`.
//! Reads Tiny 1 and 2, ProGuard, SRG and TSRG 1 and 2.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use anyhow::{bail, Context};
use serde_json::{json, Value};

use super::{names, rows, Answer, Args, Tools};

const USAGE: &str = "mappings NAME --file FILE [--from NAMESPACE] [--to NAMESPACE] [--limit N], or mappings --text LOG --file FILE --to NAMESPACE; NAME is a class, Class#member, or the simple name of either";

/// Names are in the order of the namespaces. Descriptors are written with those of the first.
#[derive(Debug, Default)]
struct Mappings {
    format: &'static str,
    namespaces: Vec<String>,
    classes: Vec<Class>,
    /// From a name in the first namespace.
    by_name: HashMap<String, usize>,
    /// Lines that make no sense.
    skipped: Vec<usize>,
}

#[derive(Debug, Default)]
struct Class {
    names: Vec<Option<String>>,
    members: Vec<Member>,
}

#[derive(Debug)]
struct Member {
    method: bool,
    descriptor: Option<String>,
    names: Vec<Option<String>>,
}

fn name(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

impl Mappings {
    fn class(&mut self, names: Vec<Option<String>>) -> usize {
        let first = names[0].clone().unwrap_or_default();
        if let Some(i) = self.by_name.get(&first) {
            // SRG names a class again and again; the first time says it all.
            return *i;
        }
        self.classes.push(Class {
            names,
            members: Vec::new(),
        });
        self.by_name.insert(first, self.classes.len() - 1);
        self.classes.len() - 1
    }

    fn parse(text: &str) -> anyhow::Result<Mappings> {
        let text = text.trim_start_matches('\u{feff}');
        let first = text
            .lines()
            .find(|l| !l.trim().is_empty() && !l.starts_with('#'));
        let first = first.context("the file is empty")?;
        let mut m = Mappings::default();
        let spaces = |l: &str| l.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        if first.starts_with("tiny\t2\t") {
            m.format = "tiny v2";
            m.namespaces = first.split('\t').skip(3).map(str::to_owned).collect();
            m.nested(text, true);
        } else if first.starts_with("v1\t") {
            m.format = "tiny v1";
            m.namespaces = first.split('\t').skip(1).map(str::to_owned).collect();
            m.tiny1(text);
        } else if first.starts_with("tsrg2 ") {
            m.format = "tsrg v2";
            m.namespaces = spaces(first).split_off(1);
            m.nested(text, false);
        } else if ["CL: ", "PK: ", "FD: ", "MD: "]
            .iter()
            .any(|p| first.starts_with(p))
        {
            m.format = "srg";
            m.namespaces = vec!["obf".into(), "srg".into()];
            m.srg(text);
        } else if first.contains(" -> ") {
            m.format = "proguard";
            m.namespaces = vec!["original".into(), "obfuscated".into()];
            m.proguard(text);
        } else if spaces(first).len() == 2 && !first.starts_with(char::is_whitespace) {
            m.format = "tsrg";
            m.namespaces = vec!["obf".into(), "srg".into()];
            m.nested(text, false);
        } else {
            bail!("neither Tiny, ProGuard, SRG nor TSRG");
        }
        anyhow::ensure!(!m.classes.is_empty(), "no class in it");
        Ok(m)
    }

    /// Tiny 2 and TSRG: members are indented below their class.
    fn nested(&mut self, text: &str, tiny: bool) {
        let count = self.namespaces.len();
        let mut class = None;
        // A member's names are without its descriptor, which stands first (Tiny) or second.
        for (i, line) in text
            .lines()
            .enumerate()
            .skip(1 - usize::from(self.format == "tsrg"))
        {
            let depth = line.len() - line.trim_start_matches('\t').len();
            let mut words: Vec<&str> = match tiny {
                true => line[depth..].split('\t').collect(),
                false => line.split_whitespace().collect(),
            };
            if words.iter().all(|w| w.is_empty()) || line.starts_with('#') || depth > 1 {
                continue;
            }
            let kind = if tiny { words.remove(0) } else { "" };
            let named = |w: &[&str]| w.iter().map(|w| name(w)).collect::<Vec<_>>();
            if depth == 0 {
                class = match (kind, words.len() == count) {
                    ("c", true) => Some(self.class(named(&words))),
                    // Packages end with a slash.
                    ("", true) if !words[0].ends_with('/') => Some(self.class(named(&words))),
                    ("", true) => None,
                    _ => {
                        self.skipped.push(i + 1);
                        None
                    }
                };
                continue;
            }
            if tiny && !matches!(kind, "f" | "m") {
                continue;
            }
            let Some(class) = class.filter(|_| words.len() >= count) else {
                self.skipped.push(i + 1);
                continue;
            };
            let descriptor = match (tiny, words.len() == count + 1) {
                (true, true) => Some(words.remove(0).to_owned()),
                (false, true) => Some(words.remove(1).to_owned()),
                (_, _) => None,
            };
            let method = match tiny {
                true => kind == "m",
                false => descriptor.as_ref().is_some_and(|d| d.starts_with('(')),
            };
            if words.len() != count {
                self.skipped.push(i + 1);
                continue;
            }
            let names = named(&words);
            self.classes[class].members.push(Member {
                method,
                descriptor,
                names,
            });
        }
    }

    fn tiny1(&mut self, text: &str) {
        let count = self.namespaces.len();
        for (i, line) in text.lines().enumerate().skip(1) {
            let words: Vec<&str> = line.split('\t').collect();
            let named = |w: &[&str]| w.iter().map(|w| name(w)).collect::<Vec<_>>();
            match words[..] {
                ["CLASS", ref rest @ ..] if rest.len() == count => {
                    let names = named(rest);
                    let first = names[0].clone().unwrap_or_default();
                    // A member may have come first.
                    match self.by_name.get(&first) {
                        Some(known) => self.classes[*known].names = names,
                        None => _ = self.class(names),
                    }
                }
                [kind @ ("FIELD" | "METHOD"), owner, descriptor, ref rest @ ..]
                    if rest.len() == count =>
                {
                    let mut unnamed = vec![None; count];
                    unnamed[0] = name(owner);
                    let class = self.class(unnamed);
                    self.classes[class].members.push(Member {
                        method: kind == "METHOD",
                        descriptor: Some(descriptor.to_owned()),
                        names: named(rest),
                    });
                }
                [""] => {}
                _ if line.starts_with('#') => {}
                _ => self.skipped.push(i + 1),
            }
        }
    }

    fn srg(&mut self, text: &str) {
        for (i, line) in text.lines().enumerate() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let split = |w: &str| {
                let (owner, member) = w.rsplit_once('/').unwrap_or(("", w));
                (owner.to_owned(), member.to_owned())
            };
            let (from, to, descriptor) = match words[..] {
                ["CL:", from, to] => {
                    self.class(vec![name(from), name(to)]);
                    continue;
                }
                ["FD:", from, to] => (from, to, None),
                ["FD:", from, descriptor, to, _] => (from, to, Some(descriptor)),
                ["MD:", from, descriptor, to, _] => (from, to, Some(descriptor)),
                ["PK:", ..] | [] => continue,
                _ if line.starts_with('#') => continue,
                _ => {
                    self.skipped.push(i + 1);
                    continue;
                }
            };
            let ((owner, from), (new_owner, to)) = (split(from), split(to));
            let class = self.class(vec![name(&owner), name(&new_owner)]);
            self.classes[class].members.push(Member {
                method: words[0] == "MD:",
                descriptor: descriptor.map(str::to_owned),
                names: vec![name(&from), name(&to)],
            });
        }
    }

    fn proguard(&mut self, text: &str) {
        let mut class = None;
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let Some((left, right)) = line.trim().split_once(" -> ") else {
                self.skipped.push(i + 1);
                continue;
            };
            if !line.starts_with(' ') {
                let new = right.trim_end_matches(':').replace('.', "/");
                class = Some(self.class(vec![name(&left.replace('.', "/")), name(&new)]));
                continue;
            }
            // `12:14:void tick(int):20:22`, with the lines left out for fields.
            let left = left.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':');
            let left = match left.rfind(')') {
                Some(end) => &left[..=end],
                None => left,
            };
            let (Some((ty, member)), Some(class)) = (left.split_once(' '), class) else {
                self.skipped.push(i + 1);
                continue;
            };
            let (member, params) = match member.split_once('(') {
                Some((m, p)) => (m, Some(p.trim_end_matches(')'))),
                None => (member, None),
            };
            // Code that was moved here from another class.
            if member.contains('.') {
                continue;
            }
            let descriptor = match params {
                Some(p) => {
                    let all: String = p.split(',').map(|t| described(t.trim())).collect();
                    format!("({all}){}", described(ty))
                }
                None => described(ty),
            };
            let new = Member {
                method: params.is_some(),
                descriptor: Some(descriptor),
                names: vec![name(member), name(right)],
            };
            // One method can have several ranges of lines.
            let known = &mut self.classes[class].members;
            let same = |m: &Member| m.descriptor == new.descriptor && m.names == new.names;
            if !known.last().is_some_and(same) {
                known.push(new);
            }
        }
    }

    fn class_name(&self, class: &Class, space: usize) -> Option<String> {
        class.names.get(space).cloned().flatten()
    }

    /// With the class names of a namespace. One without a name there keeps the first.
    fn descriptor(&self, text: &str, space: usize) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find('L') {
            let Some(end) = rest[start..].find(';') else {
                break;
            };
            let class = &rest[start + 1..start + end];
            let named = self.by_name.get(class);
            let named = named.and_then(|i| self.class_name(&self.classes[*i], space));
            out += &rest[..=start];
            out += named.as_deref().unwrap_or(class);
            out.push(';');
            rest = &rest[start + end + 1..];
        }
        out + rest
    }

    fn space(&self, given: Option<String>) -> anyhow::Result<Option<usize>> {
        let Some(given) = given else { return Ok(None) };
        let found = self.namespaces.iter().position(|n| *n == given);
        let all = self.namespaces.join(", ");
        Ok(Some(found.with_context(|| {
            format!("no namespace `{given}`; the file has {all}")
        })?))
    }

    /// The namespace that titles use, the last one with names that people gave.
    fn best(&self) -> usize {
        match self.format {
            "proguard" => 0,
            _ => (self.namespaces.iter())
                .rposition(|n| n != "id")
                .unwrap_or(0),
        }
    }
}

/// `int[]` as `[I`.
fn described(ty: &str) -> String {
    let arrays = ty.matches("[]").count();
    let base = match ty.trim_end_matches("[]") {
        "" => return String::new(),
        "void" => "V".to_owned(),
        "boolean" => "Z".to_owned(),
        "byte" => "B".to_owned(),
        "char" => "C".to_owned(),
        "short" => "S".to_owned(),
        "int" => "I".to_owned(),
        "long" => "J".to_owned(),
        "float" => "F".to_owned(),
        "double" => "D".to_owned(),
        class => format!("L{};", class.replace('.', "/")),
    };
    "[".repeat(arrays) + &base
}

fn simple(class: &str) -> &str {
    class.rsplit(['/', '$']).next().unwrap_or(class)
}

/// A mapping file, or the one inside of a jar as Yarn is published.
fn read(path: &Path) -> anyhow::Result<String> {
    let shown = path.display();
    let file = std::fs::File::open(path).with_context(|| format!("no such file: {shown}"))?;
    let mut bytes = Vec::new();
    if let Ok(mut jar) = zip::ZipArchive::new(std::io::BufReader::new(&file)) {
        let inner = [
            "mappings/mappings.tiny",
            "config/joined.tsrg",
            "config/joined.srg",
        ];
        let found = inner.iter().find(|n| jar.index_for_name(n).is_some());
        let found = found.with_context(|| format!("{shown} has no mapping file inside"))?;
        jar.by_name(found)?.read_to_end(&mut bytes)?;
    } else {
        std::io::Seek::rewind(&mut &file)?;
        (&file).read_to_end(&mut bytes)?;
    }
    String::from_utf8(bytes).with_context(|| format!("{shown} is not text"))
}

pub fn run(cx: &Tools, args: Vec<String>) -> anyhow::Result<Answer> {
    let mut args = Args::new(args, USAGE);
    let limit = args.limit(50)?;
    let file = args
        .values("--file")
        .pop()
        .context(format!("usage: {USAGE}"))?;
    let (from, to) = (args.values("--from").pop(), args.values("--to").pop());
    let text = args.values("--text").pop();
    let path = cx.cwd.join(&file);
    let mappings = Mappings::parse(&read(&path)?).with_context(|| format!("cannot read {file}"))?;
    let (from, to) = (mappings.space(from)?, mappings.space(to)?);
    if let Some(log) = text {
        args.done(0, 0)?;
        let to = to.context("--text needs --to")?;
        let log =
            std::fs::read(cx.cwd.join(&log)).with_context(|| format!("no such file: {log}"))?;
        let text = translated(&mappings, &String::from_utf8_lossy(&log), from, to);
        let data = json!({ "text": text });
        return Ok(Answer {
            ok: true,
            text,
            data,
        });
    }
    let wanted = args.done(1, 1)?.remove(0);
    let mut answer = search(&mappings, &wanted, from, to, limit);
    if !mappings.skipped.is_empty() {
        let lines: Vec<String> = mappings
            .skipped
            .iter()
            .take(5)
            .map(usize::to_string)
            .collect();
        answer.text += &format!(
            "\nnote: {} lines could not be read, such as {}",
            mappings.skipped.len(),
            lines.join(", ")
        );
    }
    answer.data["format"] = json!(mappings.format);
    answer.data["namespaces"] = json!(mappings.namespaces);
    Ok(answer)
}

fn search(
    all: &Mappings,
    wanted: &str,
    from: Option<usize>,
    to: Option<usize>,
    limit: usize,
) -> Answer {
    let wanted = wanted.replace("::", "#");
    let wanted = wanted.split('(').next().unwrap_or_default();
    let (class, member) = match wanted.split_once('#') {
        Some((c, m)) => (Some(c.replace('.', "/")), Some(m)),
        None if wanted.contains(['.', '/', '$']) => (Some(wanted.replace('.', "/")), None),
        None => (None, None),
    };
    let spaces: Vec<usize> = from.map_or_else(|| (0..all.namespaces.len()).collect(), |f| vec![f]);
    // `a.b.C`, with a package or without, and nested classes with a dot or `$`.
    let same_class = |c: &Class, s: usize, wanted: &str| {
        let Some(n) = c.names.get(s).and_then(Option::as_deref) else {
            return false;
        };
        n == wanted || n.replace('$', "/") == wanted || simple(n) == wanted
    };
    let (mut classes, mut fields, mut methods) = (Vec::new(), Vec::new(), Vec::new());
    for c in &all.classes {
        let named = |w: &str| spaces.iter().any(|s| same_class(c, *s, w));
        if member.is_none() && named(class.as_deref().unwrap_or(wanted)) {
            classes.push(row(all, c, None, to));
        }
        let looked_for = match (&class, member) {
            (Some(class), Some(member)) if named(class) => member,
            (None, None) => wanted,
            _ => continue,
        };
        for m in &c.members {
            let hit = |s: &usize| m.names[*s].as_deref() == Some(looked_for);
            if spaces.iter().any(hit) {
                let list = if m.method { &mut methods } else { &mut fields };
                list.push(row(all, c, Some(m), to));
            }
        }
    }
    classes.extend(fields);
    classes.extend(methods);
    rows(classes, limit, format!("the file has no `{wanted}`"))
}

/// An entry with its name in each namespace, or in the one asked for.
fn row(
    all: &Mappings,
    class: &Class,
    member: Option<&Member>,
    to: Option<usize>,
) -> (String, Value) {
    let kind = match member {
        None => "class",
        Some(m) if m.method => "method",
        Some(_) => "field",
    };
    let shown = |s: usize| {
        let owner = all.class_name(class, s);
        let Some(m) = member else {
            return owner.map(|o| dollars(&o));
        };
        let own = m.names[s].as_deref()?;
        let owner = owner.or_else(|| all.class_name(class, 0))?;
        let list = m.descriptor.as_deref().filter(|_| m.method);
        let list = list.map(|d| names::params(&all.descriptor(d, s)));
        Some(format!(
            "{}#{own}{}",
            dollars(&owner),
            list.unwrap_or_default()
        ))
    };
    let best = all.best();
    let title = (0..=best).rev().find_map(shown).or_else(|| shown(0));
    let title = title.unwrap_or_default();
    let width = all.namespaces.iter().map(String::len).max().unwrap_or(0);
    let mut text = format!("{kind} {title}");
    let mut named = serde_json::Map::new();
    for (s, space) in all.namespaces.iter().enumerate() {
        if to.is_some_and(|t| t != s) {
            continue;
        }
        let name = shown(s);
        text += &format!("\n  {space:width$}  {}", name.as_deref().unwrap_or("-"));
        named.insert(space.clone(), json!(name));
    }
    (
        text,
        json!({ "kind": kind, "symbol": title, "names": named }),
    )
}

/// `a/b/Outer$Inner` as the JVM writes it in stack traces.
fn dollars(class: &str) -> String {
    class.replace('/', ".")
}

/// A crash report or log with its names in another namespace. Only names that can mean one thing are
/// changed: full class names, members after their class, and numbered ones such as `method_5773`.
fn translated(all: &Mappings, text: &str, from: Option<usize>, to: usize) -> String {
    let mut classes: HashMap<String, &Class> = HashMap::new();
    let mut numbered: HashMap<&str, Option<&str>> = HashMap::new();
    for c in &all.classes {
        let sources =
            (0..all.namespaces.len()).filter(|s| *s != to && from.is_none_or(|f| f == *s));
        for s in sources {
            if let Some(n) = &c.names[s] {
                // Obfuscated names such as `a` say something only when that is asked for.
                if from.is_some() || n.contains('/') {
                    classes.entry(n.replace('/', ".")).or_insert(c);
                }
                let simple = simple(n);
                if simple.contains(|c: char| c.is_ascii_digit()) && simple.contains('_') {
                    numbered.insert(simple, c.names[to].as_deref().map(self::simple));
                }
            }
            for m in &c.members {
                let Some(n) = m.names[s].as_deref() else {
                    continue;
                };
                if n.contains('_') && n.contains(|c: char| c.is_ascii_digit()) {
                    let new = m.names[to].as_deref();
                    // The same number for different names tells nothing.
                    let known = numbered.entry(n).or_insert(new);
                    if *known != new {
                        *known = None;
                    }
                }
            }
        }
    }
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '/');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(|c| !part(c)).unwrap_or(rest.len());
        if end == 0 {
            let next = rest.chars().next().map_or(1, char::len_utf8);
            out += &rest[..next];
            rest = &rest[next..];
            continue;
        }
        let (word, after) = rest.split_at(end);
        rest = after;
        let slashes = word.contains('/');
        let dotted = word.replace('/', ".");
        let written = |name: &str| match slashes {
            true => name.to_owned(),
            false => name.replace('/', "."),
        };
        if let Some(new) = classes.get(&dotted).and_then(|c| c.names[to].as_deref()) {
            out += &written(new);
            continue;
        }
        if let Some((owner, member)) = dotted.rsplit_once('.') {
            if let Some(c) = classes.get(owner) {
                let source = |m: &&Member| {
                    let mut sources = (0..m.names.len()).filter(|s| *s != to);
                    sources.any(|s| m.names[s].as_deref() == Some(member))
                };
                let mut found: Vec<&str> = (c.members.iter().filter(source))
                    .filter_map(|m| m.names[to].as_deref())
                    .collect();
                found.sort();
                found.dedup();
                // Overloads with different names stay as they are.
                let member = if found.len() == 1 { found[0] } else { member };
                let owner = c.names[to].as_deref().map_or(owner.to_owned(), written);
                out += &format!("{owner}.{member}");
                continue;
            }
        }
        let mut pieces = Vec::new();
        let mut piece = String::new();
        for c in word.chars() {
            if matches!(c, '.' | '/' | '$') {
                pieces.push(std::mem::take(&mut piece));
                pieces.push(c.to_string());
            } else {
                piece.push(c);
            }
        }
        pieces.push(piece);
        for p in pieces {
            out += numbered.get(p.as_str()).copied().flatten().unwrap_or(&p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY2: &str = "tiny\t2\t0\tofficial\tintermediary\tnamed\nc\tbsr\tnet/minecraft/class_1297\tnet/minecraft/entity/Entity\n\tm\t(Lbsr;I)V\tl\tmethod_5773\ttick\n\t\tp\t1\t\t\tother\n\tc\ta comment\n\tf\tI\tb\tfield_1\tage\nc\tx\tnet/minecraft/class_2\t\n";

    #[test]
    fn a_name_is_found_in_every_namespace() {
        let m = Mappings::parse(TINY2).unwrap();
        assert!(m.skipped.is_empty(), "{:?}", m.skipped);
        let expected = "method net.minecraft.entity.Entity#tick(net.minecraft.entity.Entity, int)\n  official      bsr#l(bsr, int)\n  intermediary  net.minecraft.class_1297#method_5773(net.minecraft.class_1297, int)\n  named         net.minecraft.entity.Entity#tick(net.minecraft.entity.Entity, int)";
        for wanted in [
            "method_5773",
            "net.minecraft.entity.Entity#tick",
            "bsr#l",
            "tick",
        ] {
            assert_eq!(search(&m, wanted, None, None, 50).text, expected);
        }
        let class = search(&m, "class_2", None, None, 50).text;
        assert_eq!(class, "class net.minecraft.class_2\n  official      x\n  intermediary  net.minecraft.class_2\n  named         -");
        let log = "at net.minecraft.class_1297.method_5773(class_1297.java:5) field_1 other";
        let named = translated(&m, log, None, 2);
        assert_eq!(
            named,
            "at net.minecraft.entity.Entity.tick(Entity.java:5) age other"
        );
    }

    #[test]
    fn every_format_says_the_same() {
        let files = [
            "v1\tobf\tsrg\nCLASS\ta\tp/Entity\nMETHOD\ta\t(La;[I)V\tb\ttick\nFIELD\ta\tI\tc\tage\n",
            "p.Entity -> a:\n    int age -> c\n    1:4:void tick(p.Entity,int[]):10:13 -> b\n    5:5:void tick(p.Entity,int[]):20 -> b\n    6:6:void p.Other.gone():1:1 -> b\n",
            "PK: ./ p\nCL: a p/Entity\nFD: a/c p/Entity/age\nMD: a/b (La;[I)V p/Entity/tick (Lp/Entity;[I)V\n",
            "a p/Entity\n\tb (La;[I)V tick\n\tc age\n",
            "tsrg2 obf srg id\na p/Entity 1\n\tb (La;[I)V tick 2\n\t\t0 o p 3\n\tc I age 4\n",
        ];
        for file in files {
            let m = Mappings::parse(file).unwrap();
            assert!(m.skipped.is_empty(), "{}: {:?}", m.format, m.skipped);
            let found = search(&m, "b", None, None, 50);
            let first = found.text.lines().next().unwrap();
            assert_eq!(
                first, "method p.Entity#tick(p.Entity, int[])",
                "{}",
                m.format
            );
            let found = search(&m, "a#c", None, None, 50).text;
            assert!(
                found.starts_with("field p.Entity#age"),
                "{}: {found}",
                m.format
            );
        }
        assert!(Mappings::parse("hello world, this is text").is_err());
    }
}
