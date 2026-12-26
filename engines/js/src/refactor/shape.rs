//! `run find` and `run replace`: code by its shape, with names that mean what they mean in the project.

use super::fixes::{gone, wide};
use super::pattern::{Capture, Match, Parsed, Pattern, Place, kind_of, words};
use super::{Edit, File, changes, imports, offset, scope, with_file};
use crate::tasks::{answer, count, options, place};
use crate::{Answer, Engine, failure, text};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use tsrs_ast::{self as ast, Kind, Node, Symbol, SymbolFlags};
use tsrs_checker::{ObjectFlags, Type, TypeFlags};
use tsrs_core::P;

/// So many places are printed; the data has all.
const PRINTED: usize = 100;

/// What a name stands for.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Meaning {
    /// What a file declares for others or for all of itself: the place.
    Declared(String),
    /// A variable or parameter of a function.
    Local,
    Unknown,
}

impl Meaning {
    fn shown(&self) -> &str {
        match self {
            Meaning::Declared(place) => place,
            Meaning::Local => "variables of functions",
            Meaning::Unknown => "a name that nothing declares",
        }
    }
}

/// A file with code of the shape, and what the names of the pattern mean at each place.
struct Hits {
    path: PathBuf,
    places: Vec<Hit>,
}

struct Hit {
    range: Range<usize>,
    line: usize,
    column: usize,
    text: String,
    meanings: BTreeMap<String, Meaning>,
}

struct Asked<'a> {
    pattern: Pattern,
    /// `a=string`: a placeholder and its type.
    types: Vec<(&'a str, &'a str)>,
}

pub fn run(e: &Engine, cwd: &Path, replaces: bool, args: &[&str]) -> Answer {
    let apply = replaces && args.contains(&"--apply");
    let args: Vec<&str> = args.iter().copied().filter(|a| !(replaces && *a == "--apply")).collect();
    let (named, rest) = options(&args, &["--at", "--where"])?;
    let mut rest = rest.into_iter();
    let example = if replaces { "'$a == null' '$a === null'" } else { "'$a == null'" };
    let text = rest.next().ok_or_else(|| failure(format!("write a pattern in single quotes, such as {example}")))?;
    let pattern = Pattern::read(text).map_err(failure)?;
    let known = pattern.placeholders();
    let replacement = match replaces {
        true => Some(rest.next().ok_or_else(|| failure(format!("write what replaces it, such as {example}; '' takes statements out")))?),
        false => None,
    };
    let new = match replacement.map(str::trim) {
        Some("") | None => None,
        Some(t) => Some(read_new(t, &known)?),
    };
    let mut types = Vec::new();
    let mut at = None;
    for (name, value) in named {
        if name == "--at" {
            at = Some(place(cwd, value)?.0);
            continue;
        }
        let pair = value.split_once('=').map(|(a, t)| (a.trim().trim_start_matches('$'), t.trim()));
        let pair = pair.filter(|(a, _)| known.contains(&(a, false)));
        types.push(pair.ok_or_else(|| failure(format!("`--where {value}`: write a placeholder of the pattern and its type, such as '--where a=string'")))?);
    }
    let mut asked = Vec::new();
    for a in rest {
        asked.push(place(cwd, a).map_err(|x| failure(format!("{}; put a pattern in single quotes", x["message"].as_str().unwrap_or(""))))?.0);
    }
    let q = Asked { pattern, types };
    let names = q.pattern.names();
    let mut hits = find(e, &q, &asked, !names.is_empty() || !q.types.is_empty())?;

    // A name means what it means in one file, if that is asked for.
    if let Some(at) = &at {
        let there = with_file(e, &text::uri(at), |f| names.iter().map(|n| (n.to_string(), meaning_in(e, f, n))).collect::<Vec<_>>())?;
        for (n, m) in there {
            let m = m.ok_or_else(|| failure(format!("{} does not know `{n}`", shown(e, at))))?;
            hits.iter_mut().for_each(|h| h.places.retain(|p| p.meanings.get(&n).is_none_or(|own| *own == m)));
        }
        hits.retain(|h| !h.places.is_empty());
    }
    let mut several = Vec::new();
    for n in &names {
        let mut meanings: BTreeMap<&Meaning, (usize, &Path)> = BTreeMap::new();
        for h in &hits {
            for m in h.places.iter().filter_map(|p| p.meanings.get(*n)) {
                meanings.entry(m).or_insert((0, &h.path)).0 += 1;
            }
        }
        if meanings.len() > 1 {
            let all: Vec<String> = meanings.iter().map(|(m, (n, f))| format!("  {}, in {}: --at {}", m.shown(), count(*n, "place"), shown(e, f))).collect();
            several.push(format!("`{n}` has {} meanings here:\n{}", meanings.len(), all.join("\n")));
        }
    }
    let total: usize = hits.iter().map(|h| h.places.len()).sum();
    if total == 0 {
        let mut a = answer(format!("no code like `{text}`"), json!({"count": 0, "files": 0, "matches": []}))?;
        a["ok"] = json!(false);
        return Ok(a);
    }
    let Some(_) = replacement else { return listed(e, &hits, total, &several) };
    if !several.is_empty() {
        return Err(failure(format!("{}\nchoose one with --at", several.join("\n"))));
    }
    replace(e, &q, new.as_ref(), &hits, apply)
}

/// What replaces the code, and its text.
struct New {
    pattern: Pattern,
    text: String,
}

fn read_new(text: &str, known: &[(&str, bool)]) -> Result<New, Value> {
    // A placeholder alone is fine here.
    let pattern = Pattern::read_any(text).map_err(failure)?;
    for (n, many) in pattern.placeholders() {
        if !known.contains(&(n, many)) {
            let dollars = if many { "$$$" } else { "$" };
            return Err(failure(format!("the pattern has no `{dollars}{n}`")));
        }
    }
    Ok(New { pattern, text: text.to_owned() })
}

fn shown(e: &Engine, p: &Path) -> String {
    p.strip_prefix(e.root()).unwrap_or(p).display().to_string()
}

fn find(e: &Engine, q: &Asked, asked: &[PathBuf], by_meaning: bool) -> Result<Vec<Hits>, Value> {
    let mut out = Vec::new();
    let files = e.projects.lock().unwrap().everything(e.root());
    let files: BTreeSet<PathBuf> = files.into_values().flatten().collect();
    for path in &files {
        let script = path.extension().and_then(|x| x.to_str()).is_some_and(|x| matches!(x, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"));
        if !script || !(asked.is_empty() || asked.iter().any(|a| path.starts_with(a))) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(path) else { continue };
        if !q.pattern.may_be_in(&content) {
            continue;
        }
        let places = {
            let parsed = Parsed::of(&path.to_string_lossy(), &content, kind_of(path));
            let found = q.pattern.find(parsed.file);
            found.iter().map(|m| hit(parsed.file.text(), m, BTreeMap::new())).collect::<Vec<_>>()
        };
        if places.is_empty() {
            continue;
        }
        let places = match by_meaning {
            false => places,
            true => with_file(e, &text::uri(path), |f| known(e, f, q))?,
        };
        if !places.is_empty() {
            out.push(Hits { path: path.clone(), places });
        }
    }
    Ok(out)
}

fn hit(text: &str, m: &Match, meanings: BTreeMap<String, Meaning>) -> Hit {
    let p = text::position(text, m.range.start);
    let at = |k: &str| p[k].as_u64().unwrap_or(0) as usize + 1;
    Hit { range: m.range.clone(), line: at("line"), column: at("character"), text: text[m.range.clone()].to_owned(), meanings }
}

/// The places in a file with what their names mean, without those where a type is another one.
fn known(e: &Engine, f: &mut File, q: &Asked) -> Vec<Hit> {
    let mut out = Vec::new();
    for m in q.pattern.find(f.file) {
        let fits = q.types.iter().all(|(name, t)| m.captures.iter().find(|c| c.name == *name).is_some_and(|c| c.nodes.first().is_some_and(|n| has_type(f, *n, t))));
        if !fits {
            continue;
        }
        let mut meanings = BTreeMap::new();
        for n in &m.names {
            let symbol = f.checker.get_symbol_at_location_exported(*n);
            meanings.insert(n.text().to_owned(), symbol.map_or(Meaning::Unknown, |s| meaning(e, f, s)));
        }
        out.push(hit(f.text, &m, meanings));
    }
    out
}

fn meaning(e: &Engine, f: &mut File, s: P<Symbol>) -> Meaning {
    let s = f.checker.skip_alias(s);
    let Some(&d) = s.declarations().first() else { return Meaning::Unknown };
    let root = ast::get_root_declaration(d);
    let block = ast::get_enclosing_block_scope_container(root);
    if block.is_some_and(|b| !matches!(b.kind(), Kind::SourceFile | Kind::ModuleDeclaration | Kind::ModuleBlock)) && !ast::is_class_element(d) {
        return Meaning::Local;
    }
    let Some(source) = ast::get_source_file_of_node(d) else { return Meaning::Unknown };
    let line = source.text()[..offset(d.end()).min(source.text().len())].matches('\n').count() + 1;
    Meaning::Declared(format!("{}:{line}", shown(e, Path::new(source.file_name()))))
}

/// What a name means at the top of a file.
fn meaning_in(e: &Engine, f: &mut File, name: &str) -> Option<Meaning> {
    let place = f.file.statements().nodes().first().copied()?;
    let all = SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Namespace | SymbolFlags::Alias;
    let s = f.checker.resolve_name_exported(name, place, all, false)?;
    Some(meaning(e, f, s))
}

/// Whether a value has a type that is written or named like this, or builds on one.
fn has_type(f: &mut File, n: P<Node>, wanted: &str) -> bool {
    let t = f.checker.get_type_at_location(n);
    let same = |a: &str| a.chars().filter(|c| !c.is_whitespace()).eq(wanted.chars().filter(|c| !c.is_whitespace()));
    let mut open: Vec<P<Type>> = vec![t];
    let mut seen = 0;
    while let Some(t) = open.pop() {
        seen += 1;
        let general = wide(f, t);
        let named = |f: &mut File, t: P<Type>| same(&f.checker.type_to_string_exported(t)) || t.symbol().is_some_and(|s| same(s.name()));
        if named(f, t) || named(f, general) {
            return true;
        }
        if t.flags().intersects(TypeFlags::TypeParameter) {
            open.extend(f.checker.get_base_constraint_of_type_exported(t).filter(|c| *c != t));
        }
        let interface = t.symbol().is_some_and(|s| s.flags().intersects(SymbolFlags::Class | SymbolFlags::Interface));
        if interface && seen < 50 {
            let declared = t.symbol().map(|s| f.checker.get_declared_type_of_symbol_exported(s));
            if let Some(d) = declared.filter(|d| d.object_flags().intersects(ObjectFlags::ClassOrInterface)) {
                open.extend(f.checker.get_base_types_exported(d));
            }
        }
    }
    false
}

fn listed(e: &Engine, hits: &[Hits], total: usize, several: &[String]) -> Answer {
    let (mut lines, mut data) = (Vec::new(), Vec::new());
    for h in hits {
        let file = shown(e, &h.path);
        for p in &h.places {
            let mut all = p.text.lines();
            let first = all.next().unwrap_or("");
            lines.push(format!("{file}:{}:{}  {first}{}", p.line, p.column, if all.next().is_some() { " …" } else { "" }));
            data.push(json!({"file": file, "line": p.line, "column": p.column, "text": p.text}));
        }
    }
    let mut out = cut(&lines);
    out += &format!("\n\n{} in {}", count(total, "place"), count(hits.len(), "file"));
    for s in several {
        out += &format!("\n{s}");
    }
    let mut a = json!({"count": total, "files": hits.len(), "matches": data});
    if !several.is_empty() {
        a["meanings"] = json!(several);
    }
    answer(out, a)
}

fn cut(lines: &[String]) -> String {
    let mut out = lines.iter().take(PRINTED).cloned().collect::<Vec<_>>().join("\n");
    if lines.len() > PRINTED {
        out += &format!("\n… and {} more; name a file or folder, or take --json", lines.len() - PRINTED);
    }
    out
}

/// What changes in one file.
struct Change {
    edit: Value,
    /// Line, column, old and new text.
    places: Vec<(usize, usize, String, String)>,
    /// Places that stay, with the reason.
    left: Vec<(usize, String)>,
    unknown: BTreeSet<String>,
}

fn replace(e: &Engine, q: &Asked, new: Option<&New>, hits: &[Hits], apply: bool) -> Answer {
    let (mut lines, mut data, mut left, mut edits) = (Vec::new(), Vec::new(), Vec::new(), serde_json::Map::new());
    let mut unknown: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total = 0;
    for h in hits {
        let uri = text::uri(&h.path);
        let file = shown(e, &h.path);
        let c = with_file(e, &uri, |f| in_file(f, &uri, q, new, h))?.map_err(failure)?;
        for (line, column, old, new) in &c.places {
            total += 1;
            lines.push(format!("{file}:{line}:{column}\n- {}\n+ {}", old.replace('\n', "\n- "), new.replace('\n', "\n+ ")));
            data.push(json!({"file": file, "line": line, "column": column, "text": old, "new": new}));
        }
        left.extend(c.left.into_iter().map(|(line, why)| format!("{file}:{line}: {why}")));
        for n in c.unknown {
            unknown.entry(n).or_default().push(file.clone());
        }
        if !c.places.is_empty()
            && let Some(own) = c.edit["changes"].as_object()
        {
            edits.extend(own.clone());
        }
    }
    let mut out = cut(&lines);
    let places = format!("{} in {}", count(total, "place"), count(edits.len(), "file"));
    let mut a = json!({"count": total, "files": edits.len(), "matches": data});
    let uris: Vec<String> = edits.keys().cloned().collect();
    if apply && total > 0 {
        let before = errors(e, &uris);
        let changed = crate::to_typescript::write(e, &json!({"changes": edits}))?;
        e.files_changed(&changed);
        let mut after = errors(e, &uris);
        for x in &before {
            if let Some(i) = after.iter().position(|a| a.1 == x.1) {
                after.remove(i);
            }
        }
        out += &format!("\n\nreplaced {places}");
        let new: Vec<String> = after.into_iter().map(|(at, message)| format!("{at} {message}")).collect();
        out += &if new.is_empty() { "\nno new errors in these files".into() } else { format!("\nnew errors:\n{}", new.join("\n")) };
        a["applied"] = json!(true);
        a["new_errors"] = json!(new);
    } else {
        out += &format!("\n\n{places}{}", if total > 0 { "; `--apply` writes the changes" } else { "" });
    }
    if !left.is_empty() {
        out += &format!("\nleft as they are:\n  {}", left.join("\n  "));
        a["left"] = json!(left);
    }
    for (n, files) in unknown {
        out += &format!("\n`{n}` is not known in {}{}, and no other file imports it", files[0], if files.len() > 1 { format!(" and {} more", files.len() - 1) } else { String::new() });
    }
    let mut a = answer(out, a)?;
    a["ok"] = json!(total > 0);
    Ok(a)
}

fn errors(e: &Engine, uris: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for u in uris {
        let Ok(found) = e.ask("textDocument/diagnostic", json!({"textDocument": {"uri": u}})) else { continue };
        let file = text::path_of(u).map_or_else(String::new, |p| shown(e, &p));
        for d in found["items"].as_array().into_iter().flatten().filter(|d| d["severity"] == 1) {
            let message = d["message"].as_str().unwrap_or("").lines().next().unwrap_or("").to_owned();
            out.push((format!("{file}:{}", d["range"]["start"]["line"].as_u64().unwrap_or(0) + 1), message));
        }
    }
    out
}

struct Rewriter<'a> {
    matches: Vec<Match>,
    new: Option<&'a New>,
}

fn in_file(f: &mut File, uri: &str, q: &Asked, new: Option<&New>, hits: &Hits) -> Result<Change, String> {
    let (mut matches, mut left) = (Vec::new(), Vec::new());
    for m in q.pattern.find(f.file) {
        if !hits.places.iter().any(|h| h.range == m.range) {
            continue;
        }
        let statement = ast::is_statement(m.node) || ast::is_class_element(m.node);
        if new.is_none() && !statement {
            return Err("only statements and members can be taken out; write what replaces this".into());
        }
        match stays(f, &m, new) {
            Some(why) => left.push((f.line(m.range.start), why.to_owned())),
            None => matches.push(m),
        }
    }
    let r = Rewriter { matches, new };
    let mut edits = Vec::new();
    let mut places = Vec::new();
    let mut end = 0;
    for i in 0..r.matches.len() {
        let m = &r.matches[i];
        if m.range.start < end {
            continue;
        }
        end = m.range.end;
        let p = text::position(f.text, m.range.start);
        let at = |k: &str| p[k].as_u64().unwrap_or(0) as usize + 1;
        let text = r.rewrite(f, i);
        places.push((at("line"), at("character"), f.text[m.range.clone()].to_owned(), text.clone()));
        edits.push(if text.is_empty() { gone(f, &m.range) } else { Edit { at: m.range.clone(), text } });
    }
    let mut unknown = BTreeSet::new();
    if let Some(new) = new.filter(|_| !edits.is_empty()) {
        for n in new.pattern.names() {
            let missing = r.matches.iter().any(|m| !f.name_is_known(n, m.node));
            if !missing {
                continue;
            }
            match imports::usual(f, n) {
                Some(way) => edits.push(imports::edit(f, n, &way, false)),
                None => _ = unknown.insert(n.to_owned()),
            }
        }
    }
    unused_imports(f, &r, &mut edits);
    Ok(Change { edit: changes(f, uri, edits), places, left, unknown })
}

/// Imports that only the replaced code used.
fn unused_imports(f: &mut File, r: &Rewriter, edits: &mut Vec<Edit>) {
    let kept = r.new.map_or_else(Vec::new, |n| n.pattern.names());
    let mut done: Vec<P<Symbol>> = Vec::new();
    let mut statements = Vec::new();
    for n in r.matches.iter().flat_map(|m| m.names.iter().copied()) {
        let Some(s) = f.checker.get_symbol_at_location_exported(n) else { continue };
        if done.iter().any(|d| scope::same(*d, s)) || kept.contains(&n.text()) {
            continue;
        }
        done.push(s);
        let import = scope::declarations(f, s).find(|d| matches!(d.kind(), Kind::ImportSpecifier | Kind::ImportClause | Kind::NamespaceImport));
        let Some(import) = import else { continue };
        let replaced = |u: P<Node>| r.matches.iter().any(|m| m.names.contains(&u));
        let used = f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().any(|u| !import.contains(Some(u)) && !replaced(u));
        let statement = ast::find_ancestor(import, |n| n.kind() == Kind::ImportDeclaration);
        if used || statements.contains(&statement) {
            continue;
        }
        // Another name was added behind it, and takes its place.
        if let Some(added) = edits.iter_mut().find(|x| import.kind() == Kind::ImportSpecifier && x.at == (f.end(import)..f.end(import))) {
            added.at.start = f.start(import);
            added.text = added.text.trim_start_matches(|c: char| c == ',' || c.is_whitespace()).to_owned();
            statements.push(statement);
            continue;
        }
        if let Some(edit) = super::fixes::import(f, import).filter(|x| edits.iter().all(|o| o.at.end < x.at.start || x.at.end < o.at.start)) {
            statements.push(statement);
            edits.push(edit);
        }
    }
}

/// Why a place can't be rewritten without losing something.
fn stays(f: &File, m: &Match, new: Option<&New>) -> Option<&'static str> {
    let places = new.map_or_else(Vec::new, |n| n.pattern.at(m.node).0);
    // `a?.b.c()` as a whole is `undefined` without `a`; `f(a?.b)` would not be.
    let chained = m.captures.iter().filter(|c| c.nodes.first().is_some_and(|n| ast::is_optional_chain(*n) && is_head(*n, m.node))).find(|c| places.iter().any(|p| p.name == c.name && !is_head(p.node, new.expect("it has places").pattern.at(m.node).1)));
    if ast::is_optional_chain(m.node) && chained.is_some() {
        return Some("it goes on from a `?.`");
    }
    let mut kept: Vec<Range<usize>> = m.captures.iter().map(|c| c.range.clone()).collect();
    if let Some(new) = new {
        kept.extend(unchanged(f, m, &places, &new.text).into_iter().flatten());
    }
    scope::walk(f.file.as_node(), &mut |n| {
        if f.end(n) <= m.range.start || offset(n.pos()) >= m.range.end {
            return false;
        }
        if matches!(n.kind(), Kind::StringLiteral | Kind::NoSubstitutionTemplateLiteral | Kind::TemplateHead | Kind::TemplateMiddle | Kind::TemplateTail | Kind::RegularExpressionLiteral | Kind::JsxText) {
            kept.push(f.start(n)..f.end(n));
        }
        true
    });
    kept.sort_by_key(|r| r.start);
    let mut at = m.range.start;
    for r in kept.into_iter().chain(std::iter::once(m.range.end..m.range.end)) {
        let between = f.text.get(at..r.start).unwrap_or("");
        if between.contains("//") || between.contains("/*") {
            return Some("there is a comment in it, which would be lost");
        }
        at = at.max(r.end);
    }
    None
}

/// Whether `n` is what a chain such as `n.a(1)[2]` starts from.
fn is_head(mut n: P<Node>, chain: P<Node>) -> bool {
    while n != chain {
        let Some(p) = n.parent().filter(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NonNullExpression) && p.expression() == Some(n)) else { return false };
        n = p;
    }
    true
}

/// The code before, between and after the placeholders of the new text, where it is there already.
/// Its lines and comments stay as they are.
fn unchanged(f: &File, m: &Match, places: &[Place], new: &str) -> Vec<Option<Range<usize>>> {
    let there = |i: usize| {
        let c = m.captures.iter().find(|c| c.name == places[i].name)?;
        match places[..i].iter().filter(|p| p.name == c.name).count() {
            0 => Some(c.range.clone()),
            n => c.again.get(n - 1).cloned(),
        }
    };
    let segment = |i: usize, arrow: bool| {
        let (before, after) = (i.checked_sub(1), Some(i).filter(|i| *i < places.len()));
        let new = &new[before.map_or(0, |p| places[p].range.end)..after.map_or(new.len(), |p| places[p].range.start)];
        let start = before.map_or(Some(m.range.start), |p| Some(there(p)?.end))?;
        let end = after.map_or(Some(m.range.end), |p| Some(there(p)?.start))?;
        (start <= end && words(new, arrow) == words(&f.text[start..end], arrow)).then_some(start..end)
    };
    // `a => b` for `($a) => $b`, if all of it can stay.
    let arrow: Vec<_> = (0..=places.len()).map(|i| segment(i, m.node.kind() == Kind::ArrowFunction)).collect();
    if arrow.iter().all(Option::is_some) { arrow } else { (0..=places.len()).map(|i| segment(i, false)).collect() }
}

impl Rewriter<'_> {
    /// Some code with every match in it replaced.
    fn filled(&self, f: &File, range: Range<usize>) -> String {
        let mut out = String::new();
        let mut from = range.start;
        for (i, m) in self.matches.iter().enumerate() {
            if m.range.start >= from && m.range.end <= range.end {
                out += &f.text[from..m.range.start];
                out += &self.rewrite(f, i);
                from = m.range.end;
            }
        }
        out + &f.text[from..range.end]
    }

    /// The new text for a match.
    fn rewrite(&self, f: &File, i: usize) -> String {
        let m = &self.matches[i];
        let Some(new) = self.new else { return String::new() };
        let (places, root) = new.pattern.at(m.node);
        let indent = f.indent(m.range.start);
        let kept = unchanged(f, m, &places, &new.text);
        let mut out = String::new();
        let mut from = 0;
        for (p, kept) in places.iter().zip(&kept) {
            let c = m.captures.iter().find(|c| c.name == p.name).expect("checked before");
            let (mut start, mut end) = (p.range.start, p.range.end);
            if c.nodes.is_empty() {
                // With the comma that parted it from what is there.
                let after = &new.text[end..];
                let before = new.text[..start].trim_end();
                if after.trim_start().starts_with(',') {
                    end += after.len() - after.trim_start().len() + 1;
                    end += new.text[end..].len() - new.text[end..].trim_start().len();
                } else if before.ends_with(',') {
                    start = before.len() - 1;
                }
            }
            match kept {
                Some(r) => out += &f.text[r.clone()],
                None => out += &new.text[from.min(start)..start].replace('\n', &format!("\n{indent}")),
            }
            out += &self.captured(f, c, p.node);
            from = end;
        }
        match kept.last() {
            Some(Some(r)) => out += &f.text[r.clone()],
            _ => out += &new.text[from..].replace('\n', &format!("\n{indent}")),
        }
        if ast::is_statement(m.node) {
            let old = &f.text[m.range.clone()];
            if old.ends_with(';') && !out.ends_with([';', '}']) {
                out.push(';');
            } else if !old.ends_with(';') && f.semi.is_empty() && out.ends_with(';') {
                out.pop();
            }
        } else if parentheses(m.node, root) && root.kind() != Kind::Identifier
            || lone(&places, new) && self.lone_needs(m)
            || out.starts_with('{') && ast::is_expression(root) && !f.text[m.range.clone()].starts_with('{') && begins_body(f, m.node)
        {
            out = format!("({out})");
        }
        // Where the line began with `(` before, it is fine.
        let first = |t: &str| t.chars().next();
        let guard = if first(&f.text[m.range.clone()]) == first(&out) || !f.semi.is_empty() { "" } else { f.semicolon_before(m.node, &out) };
        format!("{guard}{out}")
    }

    /// Whether the code of the only placeholder needs parentheses in the place of the match.
    fn lone_needs(&self, m: &Match) -> bool {
        let new = self.new.expect("there is one");
        let name = new.pattern.placeholders()[0].0;
        let n = m.captures.iter().find(|c| c.name == name).and_then(|c| c.nodes.first());
        n.is_some_and(|n| parentheses(m.node, ast::skip_parentheses(*n)))
    }

    fn captured(&self, f: &File, c: &Capture, at: P<Node>) -> String {
        let [n] = c.nodes[..] else { return self.filled(f, c.range.clone()) };
        let bare = ast::skip_parentheses(n);
        // Between brackets and commas they are not needed. Elsewhere someone wanted them.
        let apart = at.parent().is_some_and(|p| match p.kind() {
            Kind::CallExpression | Kind::NewExpression => p.expression() != Some(at),
            Kind::ArrayLiteralExpression | Kind::TemplateSpan | Kind::JsxExpression => true,
            _ => false,
        });
        if bare != n && !apart {
            return self.filled(f, c.range.clone());
        }
        let text = self.filled(f, if bare == n { c.range.clone() } else { f.start(bare)..f.end(bare) });
        if parentheses(at, bare) { format!("({text})") } else { text }
    }
}

/// Whether a call is in what `new` would make an object of.
fn calls(mut n: P<Node>) -> bool {
    while let Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::NonNullExpression = n.kind() {
        let Some(e) = n.expression() else { return true };
        n = e;
    }
    !matches!(n.kind(), Kind::Identifier | Kind::ThisKeyword | Kind::ParenthesizedExpression)
}

/// Whether `{` at the start of a node would begin a block.
fn begins_body(f: &File, n: P<Node>) -> bool {
    let start = f.start(n);
    let mut n = n;
    while let Some(p) = n.parent().filter(|p| f.start(*p) == start && !ast::is_statement(*p)) {
        n = p;
    }
    n.parent().is_some_and(|p| p.kind() == Kind::ArrowFunction && p.body() == Some(n) || p.kind() == Kind::ExpressionStatement)
}

/// Whether what replaces the code is nothing but one placeholder.
fn lone(places: &[Place], new: &New) -> bool {
    matches!(places, [p] if !p.many && p.range.len() == new.text.len())
}

/// Whether `n` needs parentheses in the place of `at`.
fn parentheses(at: P<Node>, n: P<Node>) -> bool {
    let Some(p) = at.parent() else { return false };
    if ast::is_jsx_tag_name(at) {
        return false;
    }
    if ast::is_expression(n) {
        let body = p.kind() == Kind::ArrowFunction && p.body() == Some(at) && n.kind() == Kind::ObjectLiteralExpression;
        let head = matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression) && p.expression() == Some(at);
        match n.kind() {
            Kind::NonNullExpression => return false,
            Kind::PropertyAccessExpression if p.kind() == Kind::NewExpression => return p.expression() == Some(at) && calls(n),
            // The chain goes on, as it did.
            _ if ast::is_optional_chain(n) && head => return false,
            Kind::JsxElement | Kind::JsxSelfClosingElement | Kind::JsxFragment => return head,
            _ => {}
        }
        return body || scope::needs_parentheses(at, ast::get_expression_precedence(n));
    }
    let loose = matches!(n.kind(), Kind::UnionType | Kind::IntersectionType | Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType | Kind::TypeOperator | Kind::InferType);
    loose
        && match p.kind() {
            Kind::ArrayType | Kind::TypeOperator | Kind::OptionalType => true,
            Kind::IndexedAccessType => p.as_indexed_access_type_node().object_type == at,
            Kind::UnionType | Kind::IntersectionType => !matches!(n.kind(), Kind::TypeOperator) && n.kind() != p.kind(),
            _ => false,
        }
}
