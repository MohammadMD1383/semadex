//! Files and folders that move, with every import. tsrs corrects those in the files it reads. The
//! rest is done here: Vue files and the like, and paths in calls such as `vi.mock("./a")`.

use crate::graph::{SOURCES, is_mixed, resolve, script_ranges};
use crate::text::{self, mentions};
use crate::{Answer, Engine, commonjs, refactor};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Move {
    old: PathBuf,
    new: PathBuf,
}

/// Where a path is afterwards.
fn after(moves: &[Move], p: &Path) -> PathBuf {
    let to = |m: &Move| Some(if p == m.old { m.new.clone() } else { m.new.join(p.strip_prefix(&m.old).ok()?) });
    moves.iter().find_map(to).unwrap_or_else(|| p.to_owned())
}

/// JavaScript that becomes TypeScript.
fn is_new_language(m: &Move) -> bool {
    let ending = |p: &Path| p.extension().and_then(|x| x.to_str()).unwrap_or("").to_owned();
    matches!(&*ending(&m.old), "js" | "jsx" | "mjs" | "cjs") && matches!(&*ending(&m.new), "ts" | "tsx" | "mts" | "cts") && m.old.is_file()
}

/// `./a.js` goes on meaning `a.ts`, except where a project wants `./a.ts`, or has no TypeScript yet.
fn compiled_names(e: &Engine, m: &Move, edit: &mut Value) {
    let (Some(name), Some(x)) = (m.new.file_name().and_then(|n| n.to_str()), m.new.extension().and_then(|x| x.to_str())) else { return };
    let compiled = format!("{}{}", name.strip_suffix(x).unwrap_or(name), x.replace("tsx", "js").replace("ts", "js"));
    for d in edit["documentChanges"].as_array_mut().into_iter().flatten() {
        let Some(file) = d["textDocument"]["uri"].as_str().and_then(text::path_of) else { continue };
        let config = file.ancestors().skip(1).take_while(|d| d.starts_with(e.root())).map(|d| d.join("tsconfig.json")).find(|c| c.is_file());
        let Some(config) = config.and_then(|c| std::fs::read_to_string(c).ok()) else { continue };
        if config.contains("allowImportingTsExtensions") || config.contains("rewriteRelativeImportExtensions") || config.contains("erasableSyntaxOnly") {
            continue;
        }
        for x in d["edits"].as_array_mut().into_iter().flatten() {
            let to = x["newText"].as_str().and_then(|t| Some(format!("{}{compiled}", t.strip_suffix(name)?)));
            if let Some(to) = to {
                x["newText"] = json!(to);
            }
        }
    }
}

/// Without `.` and `..`.
fn plain(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => _ = out.pop(),
            c => out.push(c),
        }
    }
    out
}

/// The file that a path in code means.
fn file_at(p: &Path) -> Option<PathBuf> {
    if p.is_file() {
        return Some(p.to_owned());
    }
    let base = p.to_str()?;
    let with = |base: &str| SOURCES.iter().map(|x| PathBuf::from(format!("{base}.{x}"))).find(|f| f.is_file());
    // `./a.js` for `a.ts`
    let compiled = || base.rsplit_once('.').filter(|(_, x)| x.ends_with("js") || *x == "jsx").and_then(|(b, _)| with(b));
    with(base).or_else(compiled).or_else(|| with(&format!("{base}/index")))
}

/// The way from a folder to a file, as an import writes it.
fn relative(from: &Path, to: &Path) -> String {
    let (a, b): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: Vec<String> = a[same..].iter().map(|_| "..".to_owned()).collect();
    if out.is_empty() {
        out.push(".".into());
    }
    out.extend(b[same..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    out.join("/")
}

/// `new` written as `spec` writes `old`: with its ending, that of the compiled file, or none.
fn styled(spec: &str, old: &Path, new: &str) -> String {
    let name = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or(p).to_owned();
    let old_name = old.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
    let last = name(spec);
    if last == old_name {
        return new.to_owned();
    }
    let Some((base, ending)) = new.rsplit_once('.') else { return new.to_owned() };
    let (old_base, _) = old_name.rsplit_once('.').unwrap_or((&old_name, ""));
    if let Some(x) = last.strip_prefix(old_base).and_then(|x| x.strip_prefix('.')) {
        // `.js` for a `.ts` file. A file with another ending than before has another one here too.
        let same = old.extension().is_some_and(|e| e == ending);
        let compiled = ending.replace("tsx", "js").replace("ts", "js");
        return format!("{base}.{}", if same { x } else { &compiled });
    }
    // `./folder` for `./folder/index.ts`
    let folder = last != old_base;
    match base.strip_suffix("/index") {
        Some(dir) if folder || old_base != "index" => if dir == "." || dir.ends_with("..") { format!("{dir}/") } else { dir.to_owned() },
        _ => base.to_owned(),
    }
}

/// What names that are no relative paths lead to: `@/lib/a`, `$lib/a.svelte`, `src/a`.
struct Names<'a> {
    root: &'a Path,
    moves: &'a [Move],
    /// By folder and name.
    known: RefCell<HashMap<(PathBuf, String), Option<PathBuf>>>,
}

impl Names<'_> {
    /// The moved file that a name means, the folder that the first part of the name stands for, and
    /// how many parts of the name are that first part.
    fn alias(&self, spec: &str, file: &Path) -> Option<(PathBuf, PathBuf, usize)> {
        let parts: Vec<&str> = spec.split('/').collect();
        let tails = || (1..parts.len()).map(|n| (n, parts[n..].join("/")));
        // Most names have nothing in common with what moves, and need no closer look.
        let near = |m: &Move| tails().any(|(_, end)| m.old.ancestors().any(|a| file_at(&a.join(&end)).is_some_and(|f| f.starts_with(&m.old))));
        if spec.starts_with('.') || !self.moves.iter().any(near) {
            return None;
        }
        let dir = file.parent()?;
        let key = (dir.to_owned(), spec.to_owned());
        let known = self.known.borrow().get(&key).cloned();
        let old = known.unwrap_or_else(|| {
            let found = resolve(self.root, dir, spec).or_else(|| Self::by_habit(dir, &parts));
            self.known.borrow_mut().insert(key, found.clone());
            found
        })?;
        if !self.moves.iter().any(|m| old.starts_with(&m.old)) {
            return None;
        }
        tails().find_map(|(n, end)| old.ancestors().skip(1).find(|a| file_at(&a.join(&end)).as_ref() == Some(&old)).map(|a| (old.clone(), a.to_owned(), n)))
    }

    /// `$lib` of SvelteKit, and aliases that only a bundler knows or that lead to a file TypeScript
    /// does not read: `@/A.vue` is in the package, or in a folder right below, such as `src`.
    fn by_habit(dir: &Path, parts: &[&str]) -> Option<PathBuf> {
        let package = dir.ancestors().find(|d| d.join("package.json").is_file())?;
        let end = parts[1..].join("/");
        if parts[0] == "$lib" {
            return file_at(&package.join("src/lib").join(end));
        }
        if !matches!(parts[0], "@" | "~" | "#" | "@@" | "~~") {
            return file_at(&package.join(parts.join("/")));
        }
        ["src", "app", "", "resources/js", "lib"].iter().find_map(|d| file_at(&package.join(d).join(&end)))
    }
}

/// Whether it is a name that a moved file's package gives out in the `exports` of its package.json.
/// That one has to say where the file is now; users of the package keep the name.
fn is_public(spec: &str, moves: &[Move]) -> bool {
    !spec.starts_with('.') && moves.iter().any(|m| {
        let package = m.old.ancestors().skip(1).find_map(|d| std::fs::read(d.join("package.json")).ok());
        let package: Value = package.and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
        let inside = package["name"].as_str().is_some_and(|n| !n.is_empty() && spec.strip_prefix(n).is_some_and(|r| r.is_empty() || r.starts_with('/')));
        // `"./*": "./src/*.ts"` gives a file that moved another name.
        let by_pattern = |exports: &Value| {
            let name = spec.find('/').map_or("", |_| package["name"].as_str().map_or("", |n| &spec[n.len()..]));
            let covers = |k: &str| k.strip_prefix('.').and_then(|k| k.split_once('*')).is_some_and(|(a, z)| name.len() >= a.len() + z.len() && name.starts_with(a) && name.ends_with(z));
            exports.as_object().is_some_and(|o| !o.keys().any(|k| k.strip_prefix('.') == Some(name)) && o.keys().any(|k| covers(k)))
        };
        if inside && !package["exports"].is_null() && !by_pattern(&package["exports"]) {
            return true;
        }
        let config = m.old.ancestors().skip(1).find_map(crate::deno::config_in).and_then(|c| crate::deno::read(&c)).unwrap_or_default();
        !config["exports"].is_null() && config["name"].as_str().is_some_and(|n| spec.strip_prefix(n).is_some_and(|r| r.is_empty() || r.starts_with('/')))
    })
}

/// What a path in a file has to be after the moves, unless it stays.
fn corrected(spec: &str, file: &Path, names: &Names) -> Option<String> {
    let moves = names.moves;
    let (path, query) = spec.find(['?', '#']).filter(|i| *i > 0).map_or((spec, ""), |i| spec.split_at(i));
    let dir = file.parent()?;
    let new_file = after(moves, file);
    let new_dir = new_file.parent()?;
    if path.starts_with("./") || path.starts_with("../") || path == "." || path == ".." {
        let there = plain(&dir.join(path));
        let Some(old) = file_at(&there) else {
            // `@jsxImportSource ../`: a folder. `import "./made-by-a-tool"`: not there now.
            let new = after(moves, &there);
            let slash = if path.ends_with('/') { "/" } else { "" };
            return (new != there || new_dir != dir).then(|| relative(new_dir, &new) + slash + query).filter(|to| to != spec);
        };
        let new = after(moves, &old);
        if new == old && new_dir == dir {
            return None;
        }
        let to = styled(path, &old, &relative(new_dir, &new));
        return (to != path).then(|| to + query);
    }
    if is_public(path, moves) {
        return None;
    }
    let (old, base, n) = names.alias(path, file)?;
    if moves.iter().any(|m| base.starts_with(&m.old)) {
        // What the alias stands for moves, and the config says so.
        return None;
    }
    let new = after(moves, &old);
    let prefix = path.split('/').take(n).collect::<Vec<_>>().join("/");
    // The rest of the path has to be there for the alias to mean the same folder.
    let to = match new.strip_prefix(&base) {
        Ok(inside) => styled(path, &old, &format!("{prefix}/{}", crate::platform::slash(inside))),
        Err(_) => styled(path, &old, &relative(new_dir, &new)),
    };
    (to != path).then(|| to + query)
}

/// Strings that name a file.
#[derive(Default)]
struct Paths {
    /// Offsets of what is between the quotes.
    found: Vec<(usize, usize)>,
}

impl Paths {
    fn add(&mut self, s: &StringLiteral) {
        self.found.push((s.span.start as usize + 1, s.span.end as usize - 1));
    }
}

impl<'a> Visit<'a> for Paths {
    fn visit_import_declaration(&mut self, d: &ImportDeclaration<'a>) {
        self.add(&d.source);
    }

    fn visit_export_from_declaration(&mut self, d: &ExportFromDeclaration<'a>) {
        self.add(&d.source);
    }

    fn visit_export_all_declaration(&mut self, d: &ExportAllDeclaration<'a>) {
        self.add(&d.source);
    }

    fn visit_ts_import_type(&mut self, t: &TSImportType<'a>) {
        self.add(&t.source);
        walk::walk_ts_import_type(self, t);
    }

    fn visit_ts_external_module_declaration(&mut self, d: &TSExternalModuleDeclaration<'a>) {
        self.add(&d.id);
        walk::walk_ts_external_module_declaration(self, d);
    }

    fn visit_ts_external_module_reference(&mut self, r: &TSExternalModuleReference<'a>) {
        self.add(&r.expression);
    }

    fn visit_import_expression(&mut self, i: &ImportExpression<'a>) {
        if let Expression::StringLiteral(s) = &i.source {
            self.add(s);
        }
        walk::walk_import_expression(self, i);
    }

    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if let Some(Argument::StringLiteral(s)) = c.arguments.first() {
            match &c.callee {
                Expression::Identifier(f) if f.name == "require" => self.add(s),
                Expression::StaticMemberExpression(m) => {
                    let object = match &m.object {
                        Expression::Identifier(o) => o.name.as_str(),
                        // `import.meta.resolve("./a")`
                        Expression::ImportMeta(_) => "require",
                        _ => "",
                    };
                    let mocks = matches!(object, "vi" | "vitest" | "jest" | "mock")
                        && (m.property.name.ends_with("ock") || m.property.name.ends_with("ctual") || m.property.name == "unstable_mockModule" || m.property.name == "module");
                    if mocks || (object == "require" && m.property.name == "resolve") {
                        self.add(s);
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, c);
    }

    /// `new URL("./a.ts", import.meta.url)`, `new Worker("./a.js")`
    fn visit_new_expression(&mut self, n: &NewExpression<'a>) {
        if let (Expression::Identifier(f), Some(Argument::StringLiteral(s))) = (&n.callee, n.arguments.first())
            && ((f.name == "URL" && matches!(n.arguments.get(1), Some(Argument::StaticMemberExpression(m)) if m.property.name == "url"))
                || f.name == "Worker")
        {
            self.add(s);
        }
        walk::walk_new_expression(self, n);
    }
}

fn paths_in(file: &Path, source: &str) -> Vec<(usize, usize)> {
    let allocator = Allocator::default();
    let read = |code: &str, kind: SourceType| {
        let mut v = Paths::default();
        v.visit_program(&Parser::new(&allocator, code, kind).parse().program);
        v.found
    };
    if !is_mixed(file) {
        let mut out = if let Some((ts, map)) = crate::flow::for_syntax(file, source) {
            read(&ts, SourceType::tsx())
                .into_iter()
                .map(|(a, b)| (map.ts_to_orig_start(a), map.ts_to_orig_end(b)))
                .collect()
        } else {
            let kind = SourceType::from_path(file).unwrap_or_default();
            read(source, if kind.is_typescript() { kind } else { kind.with_jsx(true) })
        };
        if let Some((_, start)) = source.find("@jsxImportSource ").map(|i| (i, i + 17)) {
            out.push((start, start + source[start..].find(|c: char| c.is_whitespace() || c == '*').unwrap_or(0)));
        }
        return out;
    }
    let scripts = script_ranges(file, source);
    let mut out: Vec<_> = scripts.iter().flat_map(|r| read(&source[r.clone()], SourceType::ts()).into_iter().map(|(a, b)| (a + r.start, b + r.start))).collect();
    // `<script src="./a.ts">`, `<img src="./a.svg">`
    for (i, _) in source.match_indices(" src=") {
        let Some(q) = source[i + 5..].chars().next().filter(|c| matches!(c, '"' | '\'')) else { continue };
        let start = i + 6;
        if let Some(n) = source[start..].find(q).filter(|_| !scripts.iter().any(|r| r.contains(&start))) {
            out.push((start, start + n));
        }
    }
    out
}

/// The word that every path to a file has in it.
fn word(p: &Path) -> &str {
    let stem = |p: &Path| p.file_name().and_then(|n| n.to_str()).map_or(0, |n| n.find('.').filter(|i| *i > 0).unwrap_or(n.len()));
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match &name[..stem(p)] {
        "index" => p.parent().and_then(Path::file_name).and_then(|n| n.to_str()).unwrap_or("index"),
        w => w,
    }
}

pub fn rename_files(e: &Engine, p: &Value) -> Answer {
    let mut moves: Vec<Move> = Vec::new();
    for f in p["files"].as_array().into_iter().flatten() {
        if let (Some(old), Some(new)) = (f["oldUri"].as_str().and_then(text::path_of), f["newUri"].as_str().and_then(text::path_of)) {
            moves.push(Move { old, new });
        }
    }
    let files = e.all_files();
    let mut asked = Vec::new();
    let entry = |old: &Path, new: &Path| json!({"oldUri": text::uri(old), "newUri": text::uri(new)});
    for m in &moves {
        e.load_projects_with(word(&m.old), true);
        if m.old.is_dir() {
            // tsrs finds the project by a file, and what a config includes by the folder.
            asked.extend(e.one_of_each(&m.old).iter().map(|f| entry(f, &after(&moves, f))));
        }
        asked.push(entry(&m.old, &m.new));
    }
    let mut edit = e.ask("workspace/willRenameFiles", json!({"files": asked}))?;
    if edit.is_null() {
        edit = json!({"documentChanges": []});
    }
    crate::flow::map_workspace_edit_to_orig(&mut edit);
    // It reads configs as `compat` rewrites them, so the places are not those on the disk.
    if let Some(docs) = edit["documentChanges"].as_array_mut() {
        docs.retain(|d| !d["textDocument"]["uri"].as_str().is_some_and(|u| u.ends_with(".json")));
    }
    let names = Names { root: e.root(), moves: &moves, known: RefCell::default() };
    one_edit_each(e, &mut edit, &names);
    let start_of = |range: &Value| (range["start"]["line"].as_u64(), range["start"]["character"].as_u64());
    let mut done: HashMap<String, HashSet<_>> = HashMap::new();
    for d in commonjs::edited(&edit) {
        done.entry(d["uri"].as_str().unwrap_or("").to_owned()).or_default().insert(start_of(&d["range"]));
    }
    let missing = |f: &Path, names: &Names| {
        let mut edits = Vec::new();
        let inside = moves.iter().any(|m| f.starts_with(&m.old));
        let Ok(source) = std::fs::read_to_string(f) else { return edits };
        // From its own folder, `index.ts` is `.` or `./index.js`.
        let by_folder = |m: &Move| m.old.file_stem().is_some_and(|s| s == "index") && m.old.parent().is_some_and(|d| f.starts_with(d));
        if !inside && !moves.iter().any(|m| by_folder(m) || mentions(&source, word(&m.old)).next().is_some()) {
            return edits;
        }
        let done = done.get(&text::uri(f));
        // tsrs leaves out modules that some `declare module "./a"` adds to, besides what it never
        // looks at.
        for (start, end) in paths_in(f, &source) {
            // `..` and `../` are the same folder.
            let Some(to) = corrected(&source[start..end], f, names).filter(|t| t.trim_end_matches('/') != source[start..end].trim_end_matches('/')) else { continue };
            let range = text::range(&source, start, end);
            if !done.is_some_and(|d| d.contains(&start_of(&range))) {
                edits.push(json!({"range": range, "newText": to}));
            }
        }
        edits
    };
    let next = AtomicUsize::new(0);
    let work = || {
        let names = Names { root: e.root(), moves: &moves, known: RefCell::default() };
        let mut found = Vec::new();
        while let Some(f) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let edits = missing(f, &names);
            if !edits.is_empty() {
                found.push((f, edits));
            }
        }
        found
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let mut found: Vec<_> = std::thread::scope(|s| {
        // Deeply nested code needs more stack than a thread has by default.
        let start = |_| std::thread::Builder::new().stack_size(crate::STACK).spawn_scoped(s, work).expect("a thread can start");
        let running: Vec<_> = (0..threads).map(start).collect();
        running.into_iter().flat_map(|t| t.join().expect("a file was read")).collect()
    });
    found.sort_by_key(|(f, _)| *f);
    for (f, edits) in found {
        for change in edits {
            commonjs::add_edit(&mut edit, &text::uri(f), change);
        }
    }
    for m in moves.iter().filter(|m| is_new_language(m)) {
        compiled_names(e, m, &mut edit);
        refactor::typescript::convert(e, &m.old, &m.new, &mut edit);
    }
    let left = settings(e, &moves, &mut edit);
    if let Some((first, more)) = left.split_first() {
        let more = if more.is_empty() { " names".to_owned() } else { format!(" and {} more {} name", more.len(), if more.len() == 1 { "place" } else { "places" }) };
        e.note(&format!("{first}{more} the old path and may have to change too"));
    }
    Ok(edit)
}

/// Projects with other options can each write the same import in another way. Keeps the way it is
/// written now, or else the shortest.
fn one_edit_each(e: &Engine, edit: &mut Value, names: &Names) {
    let moves = names.moves;
    let mut all: Vec<(String, Vec<Value>)> = Vec::new();
    let Some(docs) = edit["documentChanges"].as_array_mut() else { return };
    docs.retain(|d| {
        let Some(edits) = d["edits"].as_array().filter(|_| d.get("kind").is_none()) else { return true };
        let uri = d["textDocument"]["uri"].as_str().unwrap_or("").to_owned();
        match all.iter_mut().find(|(u, _)| *u == uri) {
            Some((_, a)) => a.extend(edits.iter().cloned()),
            None => all.push((uri, edits.clone())),
        }
        false
    });
    for (uri, edits) in all {
        let (Some(file), Some(source)) = (text::path_of(&uri), e.orig_text(&uri)) else { continue };
        let mut kept: Vec<Value> = Vec::new();
        for mut new in edits {
            let at = |k: &str| text::offset(&source, &new["range"][k]);
            let spec = source.get(at("start")..at("end")).unwrap_or("");
            if is_public(spec, moves) || names.alias(spec, &file).is_some_and(|(_, base, _)| moves.iter().any(|m| base.starts_with(&m.old))) {
                continue;
            }
            if new["newText"].as_str().is_some_and(|n| n.trim_end_matches('/') == spec.trim_end_matches('/')) {
                continue;
            }
            let wanted = corrected(spec, &file, names);
            // tsrs goes by the options and forgets the ending, which the program may need to run.
            if spec.starts_with('.') && let Some(w) = &wanted {
                new["newText"] = json!(w);
            }
            let Some(old) = kept.iter_mut().find(|k| k["range"] == new["range"]) else {
                kept.push(new);
                continue;
            };
            let rank = |v: &Value| {
                let t = v["newText"].as_str().unwrap_or("");
                (wanted.as_deref() != Some(t), t.len())
            };
            if rank(&new) < rank(old) {
                *old = new;
            }
        }
        docs.push(json!({"textDocument": {"uri": uri, "version": null}, "edits": kept}));
    }
}

fn is_config(name: &str) -> bool {
    (name.starts_with("tsconfig") || name.starts_with("jsconfig")) && name.ends_with(".json")
}

/// Where the strings of a tsconfig.json are that can be paths.
fn config_paths(text: &str) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let (mut at, mut names) = (0, false);
    while let Some(i) = text[at..].find(['"', '/', ':']).map(|i| at + i) {
        let rest = &text[i..];
        at = i + 1;
        if rest.starts_with("//") {
            at = i + rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at = i + rest.find("*/").map_or(rest.len(), |n| n + 2);
        } else if rest.starts_with(':') {
            // The last one was a key. These have names, and not paths.
            let key = out.pop().map_or("", |(a, b)| &text[a..b]);
            names = matches!(key, "lib" | "types" | "customConditions" | "jsxImportSource" | "name" | "module" | "target" | "jsx" | "moduleResolution");
        } else if let Some(inner) = rest.strip_prefix('"') {
            let end = i + 1 + inner.find('"').unwrap_or(inner.len());
            if !names || text[end..].trim_start_matches('"').trim_start().starts_with(':') {
                out.push((i + 1, end));
            }
            at = end + 1;
        }
    }
    out
}

/// A path or pattern of a config after the moves, unless it stays.
fn corrected_setting(value: &str, config: &Path, moves: &[Move]) -> Option<String> {
    let dir = config.parent()?;
    let fixed = value.find('*').map_or(value, |i| &value[..i]);
    let (path, rest) = if fixed == value { (value, "") } else { value.split_at(fixed.rfind('/')?) };
    let there = plain(&dir.join(path));
    let new_config = after(moves, config);
    let new_dir = new_config.parent()?;
    let new = after(moves, &there);
    // `extends` can leave out the ending.
    let is_there = there.exists() || there.with_extension("json").exists();
    if path.is_empty() || !is_there || (new == there && new_dir == dir) {
        return None;
    }
    let to = relative(new_dir, &new);
    let to = if path.starts_with('.') { &to } else { to.strip_prefix("./").unwrap_or(&to) };
    let to = format!("{to}{rest}");
    (to != value).then_some(to)
}

/// Corrects configs, and tells where other settings and pages name what moves, by its path from
/// some folder above.
fn settings(e: &Engine, moves: &[Move], edit: &mut Value) -> Vec<String> {
    let edited = commonjs::edited(edit);
    let mut out = Vec::new();
    let walk = ignore::WalkBuilder::new(e.root()).hidden(false).require_git(false).filter_entry(|e| e.file_name() != "node_modules" && e.file_name() != ".git").build();
    for f in walk.flatten().filter(|e| e.file_type().is_some_and(|t| t.is_file())) {
        let f = f.path();
        let ending = f.extension().and_then(|x| x.to_str()).unwrap_or("");
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let settings = matches!(ending, "json" | "jsonc" | "yml" | "yaml" | "toml" | "html" | "sh") || matches!(name, "Dockerfile" | "Makefile" | "justfile") || name.contains(".config.");
        let inside = moves.iter().any(|m| f.starts_with(&m.old));
        if !settings || name.contains("lock") || (inside && !is_config(name) && !crate::deno::is_config(f)) || f.metadata().is_ok_and(|m| m.len() > 256 << 10) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        let uri = text::uri(f);
        let deno = crate::deno::is_config(f);
        let mut corrected = Vec::new();
        if is_config(name) || deno {
            let uri = text::uri(f);
            for (start, end) in config_paths(&text) {
                if let Some(to) = corrected_setting(&text[start..end], f, moves) {
                    commonjs::add_edit(edit, &uri, json!({"range": text::range(&text, start, end), "newText": to}));
                    corrected.push(start..end);
                }
            }
        }
        // `tasks` of a deno.json are commands.
        if is_config(name) {
            continue;
        }
        let is_package = name == "package.json";
        for m in moves {
            // From the nearest folder that both are in. `src/a.ts` says enough, `a.ts` alone does not.
            let Some(tail_rel) = m.old.ancestors().skip(1).find(|d| f.starts_with(d)).and_then(|d| m.old.strip_prefix(d).ok()) else { continue };
            let tail_buf = crate::platform::slash(tail_rel);
            let tail = tail_buf.as_str();
            let is_vague = !tail.contains('/') && m.old.is_dir();
            if is_vague && !is_package {
                continue;
            }
            let part_of_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
            // `"main": "src/a"` can do without the ending.
            let short = tail.rsplit_once('.').map(|(s, _)| s).filter(|s| is_package && m.old.is_file() && !s.is_empty() && !s.ends_with('/'));
            let whole = text.match_indices(tail).map(|(i, _)| i..i + tail.len());
            let short = short.into_iter().flat_map(|s| text.match_indices(s).map(|(i, _)| i..i + s.len())).filter(|r| text[r.end..].starts_with('"'));
            for r in whole.chain(short) {
                let (before, behind) = (&text[..r.start], &text[r.end..]);
                // `./posix/join.ts` has the name of `join.ts` in it, and is another file.
                let start = before.rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | '=' | '!' | '[' | '{' | ',')).map_or(0, |s| s + 1);
                let word = &text[start..r.end];
                let from = |d: &Path| {
                    let there = plain(&d.join(word));
                    there == m.old || (r.len() < tail.len() && !there.exists() && file_at(&there).as_ref() == Some(&m.old))
                };
                if (is_package || word.starts_with('.')) && f.parent().map(|d| plain(&d.join(word))).is_some_and(|p| p != m.old && p.exists()) {
                    continue;
                }
                let range = text::range(&text, start, r.end);
                let line = &range["start"]["line"];
                let known = corrected.iter().any(|c| c.contains(&r.start)) || edited.iter().any(|d| d["uri"] == uri.as_str() && d["range"]["start"]["line"] == *line);
                if before.ends_with(part_of_name) || behind.starts_with(part_of_name) || known {
                    continue;
                }
                // `"exports": {"./a": ..}` is the name that others use.
                if is_package && behind.trim_start_matches(|c: char| c != '"' && c != '\n').strip_prefix('"').is_some_and(|b| b.trim_start().starts_with(':')) {
                    continue;
                }
                // `lib` can be anything, `./lib` and `lib/a.js` are the folder.
                let in_files = || before.rfind('[').is_some_and(|i| before[..i].trim_end().trim_end_matches(':').trim_end().ends_with("\"files\"") && !before[i..].contains(']'));
                if is_vague && !behind.starts_with('/') && !word.starts_with("./") && !in_files() {
                    continue;
                }
                // npm runs scripts in the folder of the package. Other tools start at the top or beside their file.
                let dir = f.parent().filter(|d| from(d)).or_else(|| Some(e.root()).filter(|d| !is_package && from(d)));
                let other = f.parent().is_some_and(|d| d != e.root() && !is_package && d.join(word).exists() && e.root().join(word).exists());
                match dir {
                    Some(dir) if !is_new_language(m) && !other && !inside => {
                        let new = relative(dir, &m.new);
                        let new = if word.starts_with('.') { &new } else { new.strip_prefix("./").unwrap_or(&new) };
                        let new = if r.len() < tail.len() { new.rsplit_once('.').map_or(new, |(s, _)| s) } else { new };
                        commonjs::add_edit(edit, &uri, json!({"range": range, "newText": new}));
                        corrected.push(start..r.end);
                    }
                    _ if r.len() < tail.len() || is_vague => {}
                    _ => out.push(format!("{}:{}", crate::platform::slash(f.strip_prefix(e.root()).unwrap_or(f)), line.as_u64().unwrap_or(0) + 1)),
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_keep_their_style() {
        let old = Path::new("/p/a/b.ts");
        assert_eq!(styled("./b", old, "../c/d.ts"), "../c/d");
        assert_eq!(styled("./b.js", old, "../c/d.ts"), "../c/d.js");
        assert_eq!(styled("./b.ts", old, "../c/d.ts"), "../c/d.ts");
        assert_eq!(styled("./b", old, "./c/index.ts"), "./c");
        assert_eq!(styled("./a", Path::new("/p/a/index.ts"), "./c/index.ts"), "./c");
        assert_eq!(styled("./a/index", Path::new("/p/a/index.ts"), "./c/index.ts"), "./c/index");
        assert_eq!(styled("./A.vue", Path::new("/p/A.vue"), "./B.vue"), "./B.vue");
        assert_eq!(relative(Path::new("/p/a/x"), Path::new("/p/b/c.ts")), "../../b/c.ts");
        let c = "{ // a: \"no\"\n\"files\": [\"a/b.ts\"], \"lib\": [\"dom\"], \"paths\": {\"@/*\": [\"./a/*\"]}}";
        assert_eq!(config_paths(c).iter().map(|(a, b)| &c[*a..*b]).collect::<Vec<_>>(), ["a/b.ts", "./a/*"]);
        assert_eq!(relative(Path::new("/p"), Path::new("/p/b/c.ts")), "./b/c.ts");
    }
}
