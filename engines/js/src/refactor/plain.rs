//! Mistakes in JavaScript that nobody asked TypeScript to check. It finds them all the same, among
//! much that is no mistake where nothing has types: only what fails when it runs is told.

use super::{File, certain, lint, offset};
use crate::text;
use serde_json::{Value, json};
use rustc_hash::FxHashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tsrs_ast::{self as ast, Kind, Node, SymbolFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::P;
use tsrs_core::context::Context;

/// Names that something outside of the code brings: Node where its types are not installed, test
/// runners, and scripts that a page loads.
pub const BROUGHT: &[&str] = &[
    "__dirname", "__filename", "global", "process", "Buffer", "require", "module", "exports", "setImmediate", "clearImmediate", "gc", "Deno", "Bun", "EdgeRuntime", "WebSocketPair", "HTMLRewriter",
    "describe", "it", "test", "suite", "specify", "expect", "assert", "before", "after", "beforeEach", "afterEach", "beforeAll", "afterAll", "setup", "teardown", "suiteSetup", "suiteTeardown", "context", "xdescribe", "xit", "xtest", "xcontext", "xspecify", "fdescribe", "fit",
    "run", "bench", "jest", "vi", "vitest", "jasmine", "spyOn", "spyOnProperty", "createSpy", "createSpyObj", "fail", "pending", "cy", "Cypress", "browser", "element", "by", "protractor", "$$", "QUnit", "sinon", "chai", "should", "page", "waitUntil", "tap", "t", "Benchmark", "print", "load",
    "$", "_", "jQuery", "angular", "Vue", "React", "ReactDOM", "PropTypes", "Backbone", "Ember", "Handlebars", "Mustache", "Prism", "hljs", "MathJax", "d3", "THREE", "L", "google", "gapi", "grecaptcha", "ga", "gtag", "_gaq", "dataLayer", "FB", "fbq", "Stripe", "Sentry", "Intercom",
    "define", "requirejs", "System", "YUI", "goog", "chrome", "safari", "opera", "importScripts", "GM", "unsafeWindow", "WScript", "ActiveXObject", "PerfMarker", "meteor", "Meteor", "artifacts", "contract", "web3", "ethers", "Java", "Packages", "phantom", "casper", "attachEvent", "detachEvent",
];

/// What the comments of a file say of names that are there: `/* global a, b:writable */`.
fn announced(source: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for (i, _) in source.match_indices("/*") {
        let text = source[i + 2..].split("*/").next().unwrap_or("").trim_start_matches(['*', ' ', '\n', '\t']);
        let Some(names) = ["globals", "global", "exported"].iter().find_map(|w| text.strip_prefix(w)).filter(|t| t.starts_with(char::is_whitespace)) else { continue };
        out.extend(names.split("--").next().unwrap_or("").split([',', ' ', '\n', '\t']).map(|n| n.split(':').next().unwrap_or("").trim()).filter(|n| !n.is_empty()));
    }
    out
}

/// The words of a project's files, for what no single file tells: whether a name is made somewhere,
/// as `window.app = ..`, in the settings of a linter or bundler, or as a member that somebody adds.
#[derive(Default)]
pub struct Words {
    known: FxHashMap<u64, Word>,
    files: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
struct Word {
    /// The only file with it, or `MANY`.
    file: u32,
    global: bool,
    /// Stands somewhere as more than `.name`.
    member: bool,
    /// A class or object that gets members by names that only the running program knows.
    open: bool,
}

const MANY: u32 = u32::MAX;

fn hash(word: &str) -> u64 {
    let mut h = rustc_hash::FxHasher::default();
    word.hash(&mut h);
    h.finish()
}

/// Which bytes are part of a word. Of those that are not ASCII nobody asks.
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || b >= 0x80
}

impl Words {
    fn read(root: &Path) -> Words {
        let walk = ignore::WalkBuilder::new(root).hidden(false).require_git(false).filter_entry(|e| {
            // Hidden files are settings, hidden folders mostly what tools keep.
            let name = e.file_name().to_string_lossy();
            name != "node_modules" && !(e.depth() > 0 && name.starts_with('.') && name != ".storybook" && e.file_type().is_some_and(|t| t.is_dir()))
        }).build();
        let code = |p: &Path| p.extension().and_then(|x| x.to_str()).is_some_and(|x| matches!(x, "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" | "html" | "json" | "vue" | "svelte" | "ejs"));
        let settings = |p: &Path| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            ["config", "eslint", "oxlint", "jshint", "webpack", "rollup", "vite", "esbuild", "globals"].iter().any(|w| name.contains(w)) || name == "package.json"
        };
        let wanted = |p: &PathBuf| (settings(p) || code(p)) && !p.to_string_lossy().contains(".min.") && p.metadata().is_ok_and(|m| m.is_file() && m.len() < 1 << 20);
        let files: Vec<PathBuf> = walk.flatten().map(ignore::DirEntry::into_path).filter(wanted).collect();
        let next = AtomicUsize::new(0);
        let work = &|| {
            let mut known = FxHashMap::default();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(p) = files.get(i) else { return known };
                if let Ok(text) = std::fs::read_to_string(p) {
                    add(&mut known, i as u32, &text, settings(p));
                }
            }
        };
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let parts: Vec<_> = std::thread::scope(|s| (0..threads).map(|_| s.spawn(work)).collect::<Vec<_>>().into_iter().filter_map(|t| t.join().ok()).collect());
        let mut parts = parts.into_iter();
        let mut known: FxHashMap<u64, Word> = parts.next().unwrap_or_default();
        for (h, w) in parts.flatten() {
            join(&mut known, h, w);
        }
        Words { known, files }
    }

    fn of(&self, name: &str) -> Option<&Word> {
        self.known.get(&hash(name))
    }

    /// A page can load any other file before a script, so for one of these it is enough that another
    /// file has the name.
    fn is_global(&self, name: &str, script: bool, here: &Path) -> bool {
        self.of(name).is_some_and(|w| w.global || script && self.files.get(w.file as usize).is_none_or(|f| f != here))
    }

    fn is_open(&self, name: &str) -> bool {
        self.of(name).is_some_and(|w| w.open)
    }

    fn is_member(&self, name: &str) -> bool {
        self.of(name).is_some_and(|w| w.member)
    }
}

fn join(known: &mut FxHashMap<u64, Word>, h: u64, w: Word) {
    let k = known.entry(h).or_insert(w);
    if k.file != w.file {
        k.file = MANY;
    }
    k.global |= w.global;
    k.member |= w.member;
    k.open |= w.open;
}

fn add(known: &mut FxHashMap<u64, Word>, file: u32, text: &str, settings: bool) {
    let bytes = text.as_bytes();
    let (mut at, mut last) = (0, 0);
    while let Some(i) = bytes[at..].iter().position(|b| is_word(*b)) {
        let start = at + i;
        let end = bytes[start..].iter().position(|b| !is_word(*b)).map_or(bytes.len(), |n| start + n);
        at = end;
        let word = &text[start..end];
        let h = hash(word);
        let mut w = Word { file, global: settings, member: false, open: false };
        let (before, after) = (&text[..start], &text[end..]);
        if after.starts_with(['[', ',', ')']) {
            let taken = || ["assign(", "assign( ", "defineProperty(", "defineProperties(", "extend(", "mixin("].iter().any(|w| before.ends_with(w));
            if word == "prototype" {
                join(known, last, Word { open: true, ..w });
            } else if taken() {
                w.open = true;
            }
        }
        last = h;
        let quoted = before.ends_with(['\'', '"', '`']);
        let after = if quoted { after.strip_prefix(['\'', '"', '`']).unwrap_or("").trim_start_matches(']') } else { after }.trim_start();
        let set = after.starts_with('=') && !after.starts_with("==");
        w.member = !before.ends_with('.') || set;
        if !settings && (set || quoted || before.ends_with(' ')) {
            let bare = before.trim_end_matches(['\'', '"', '`']).trim_end_matches('[').trim_end_matches('.');
            let of_all = |w: &&str| bare.ends_with(*w);
            w.global = set && ["window", "global", "globalThis", "self", "root", "exports"].iter().any(&of_all) || ["(global, ", "(globalThis, ", "(window, ", "(self, "].iter().any(of_all);
        }
        join(known, h, w);
    }
}

/// How sure it is that a line fails for a member that isn't there. `None`: nobody knows.
fn severity_of_member(f: &mut File, at: &std::ops::Range<usize>, typo: bool, words: &Words) -> Option<u8> {
    let name = &f.text[at.clone()];
    // Old, and still everywhere.
    if words.is_member(name) || matches!(name, "toGMTString" | "caller" | "callee") {
        return None;
    }
    let n = super::node_at(f, at)?;
    let of = n.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression)?.expression()?;
    let t = f.checker.get_type_at_location(of);
    // Of an object that starts empty nobody knows what comes.
    if t.flags().intersects(TypeFlags::Union | TypeFlags::NonPrimitive) || f.checker.get_properties_of_type(t).is_empty() {
        return None;
    }
    if t.flags().intersects(TypeFlags::StringLike | TypeFlags::NumberLike | TypeFlags::BooleanLike) {
        return Some(if typo { 1 } else { 2 });
    }
    let symbol = t.symbol()?;
    let declared = symbol.declarations().first().and_then(|d| ast::get_source_file_of_node(*d))?;
    let own = !declared.file_name().contains("/node_modules/");
    if symbol.flags().intersects(SymbolFlags::ValueModule) {
        return Some(if own { 1 } else { 2 });
    }
    // Functions get members at any time, and what an unknown class brings is unknown.
    let unknown_base = |d: P<Node>| ast::is_class_like(d) && ast::get_class_extends_heritage_element(d).and_then(|e| e.expression()).is_some_and(|b| f.checker.get_type_at_location(b).flags().intersects(TypeFlags::Any));
    if symbol.flags().intersects(SymbolFlags::Function) || symbol.declarations().iter().copied().any(unknown_base) {
        return None;
    }
    if f.program.is_source_file_default_library(declared.path()) {
        // Everybody adds to the others, as to `window` and errors, and browsers have more than is known.
        const CLOSED: [&str; 22] = [
            "Math", "JSON", "Reflect", "Atomics", "Intl", "Array", "ReadonlyArray", "String", "Number", "RegExp", "Date", "Map", "Set", "WeakMap", "WeakSet", "Promise", "ObjectConstructor", "ArrayConstructor", "NumberConstructor",
            "StringConstructor", "DateConstructor", "PromiseConstructor",
        ];
        // An array may have become one for lack of anything better.
        return CLOSED.contains(&symbol.name()).then_some(if typo { 1 } else { 2 });
    }
    // Minified code is nobody's to read.
    if f.text.len() / f.text.lines().count().max(1) > 300 {
        return None;
    }
    if symbol.flags().intersects(SymbolFlags::ObjectLiteral) {
        // One that is built up piece by piece starts as `let`, or gets its keys from somewhere.
        let name = Some(of).filter(|o| o.kind() == Kind::Identifier).map(|o| f.slice(o))?;
        let constant = f.checker.get_symbol_at_location_exported(of).map(|s| f.checker.skip_alias(s)).is_some_and(|s| s.declarations().first().is_some_and(|d| ast::get_combined_node_flags(*d).intersects(tsrs_ast::NodeFlags::Const)));
        if !constant || words.is_open(name) || f.text.contains(&format!("{name}[")) {
            return None;
        }
    }
    let mut above = vec![t];
    while let Some(t) = above.pop() {
        if t.symbol().is_some_and(|s| words.is_open(s.name())) {
            return None;
        }
        if above.len() < 20 && t.flags().intersects(TypeFlags::Object) && t.symbol().is_some_and(|s| s.flags().intersects(SymbolFlags::Class | SymbolFlags::Interface)) {
            above.extend(f.checker.get_base_types(t));
        }
    }
    // Classes and objects of the project, and the types of packages, which can lag behind.
    Some(2)
}

fn words_of(e: &crate::Engine) -> Arc<Words> {
    e.words.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| Arc::new(Words::read(e.root()))).clone()
}

/// `@private` keeps nobody from using a member in another file, and whether tsrs has seen that
/// depends on what it checked before.
pub fn leave_out_used(e: &crate::Engine, uri: &str, items: &mut Vec<Value>) {
    let unread = |d: &Value| d["code"] == 6133;
    if !items.iter().any(unread) {
        return;
    }
    let used = super::with_file(e, uri, |f| {
        let here = PathBuf::from(f.file.file_name());
        let is_used = |d: &Value| {
            let at = text::offset(f.text, &d["range"]["start"])..text::offset(f.text, &d["range"]["end"]);
            let name = f.text.get(at.clone()).unwrap_or("");
            let parent = super::node_at(f, &at).and_then(|n| n.parent()).map(|p| p.kind());
            let member = matches!(parent, Some(Kind::MethodDeclaration | Kind::PropertyDeclaration | Kind::GetAccessor | Kind::SetAccessor | Kind::PropertyAccessExpression));
            member && !name.starts_with('#') && words_of(e).of(name).is_some_and(|w| words_of(e).files.get(w.file as usize).is_none_or(|f| *f != here))
        };
        items.iter().map(|d| unread(d) && is_used(d)).collect::<Vec<_>>()
    });
    let mut used = used.unwrap_or_default().into_iter();
    items.retain(|_| !used.next().unwrap_or(false));
}

/// Whether the project is made with Flow. Not each file of it says so.
pub fn has_flow(root: &Path) -> bool {
    root.join(".flowconfig").is_file() || std::fs::read_to_string(root.join("package.json")).is_ok_and(|t| t.contains("\"flow-bin\"") || t.contains("\"hermes-parser\""))
}

/// Flow is another language, whose types tsrs reads as mistakes. The mark stands in the first comment.
pub fn is_flow(text: &str) -> bool {
    // With `@noflow` it has them, too, only unchecked.
    let mark = |t: &str| t.replace("@noflow", "@flow").split("@flow").skip(1).any(|r| r.is_empty() || r.starts_with(char::is_whitespace));
    let mut rest = text.trim_start();
    if rest.starts_with("#!") {
        rest = rest.split_once('\n').map_or("", |r| r.1).trim_start();
    }
    loop {
        let (comment, after) = if rest.starts_with("//") {
            rest.split_once('\n').unwrap_or((rest, ""))
        } else if rest.starts_with("/*") {
            rest.split_once("*/").unwrap_or((rest, ""))
        } else {
            return false;
        };
        if mark(comment) {
            return true;
        }
        rest = after.trim_start();
    }
}

pub fn errors(e: &crate::Engine, f: &mut File) -> Vec<Value> {
    let mut out = Vec::new();
    let plain = ast::is_plain_js_file(Some(f.file), f.program.options().check_js);
    let off = lint::disabled(f.text);
    for (at, why) in certain::bad_patterns(f) {
        let line = f.line(at.start);
        if !off.iter().any(|(lines, name)| lines.contains(&line) && name.as_deref().is_none_or(|n| n == "no-invalid-regexp")) {
            out.push(json!({"range": text::range(f.text, at.start, at.end), "severity": if plain { 1 } else { 2 }, "source": lint::SOURCE, "code": "no-invalid-regexp", "message": format!("this pattern throws when it runs: {why}")}));
        }
    }
    if !ast::is_plain_js_file(Some(f.file), f.program.options().check_js) || is_flow(f.text) || crate::uncovered::is_sample(e.root(), Path::new(f.file.file_name())) {
        return out;
    }
    let mut all = f.checker.get_diagnostics_exported(&Context::background(), f.file);
    // One that is like another name is only a hint.
    all.extend(f.checker.get_suggestion_diagnostics(&Context::background(), f.file).into_iter().filter(|d| matches!(d.code(), 2568 | 2570)));
    let names = announced(f.text);
    let script = !ast::is_external_or_common_js_module(f.file);
    let here = PathBuf::from(f.file.file_name());
    let packages = crate::manifests::Repository::new(e.root());
    let dynamic = f.text.contains("with (") || f.text.contains("with(");
    let words = || words_of(e);
    let file = f.file;
    for d in all.into_iter().filter(|d| d.file().is_some_and(|x| x == file)) {
        let Some(at) = d.loc().map(|l| offset(l.pos())..offset(l.end())) else { continue };
        let word = f.text.get(at.clone()).unwrap_or("");
        let rule = match d.code() {
            // A name that isn't there.
            2304 | 2552 | 2570 | 18004 => "no-undef",
            2588 => "no-const-assign",
            // `var a = require('a')` can be changed, and is one for TypeScript, too.
            2632 if f.text.lines().any(|l| l.starts_with("import ") && text::mentions(l, word).next().is_some()) => "no-import-assign",
            // An export that isn't there.
            2305 | 2614 | 2724 | 1192 => "named",
            2307 | 2882 if word.trim_matches(['\'', '"', '`']).starts_with('.') && !word.contains(".node") && packages.is_missing(here.parent().unwrap_or(&here), word.trim_matches(['\'', '"', '`']).split(['?', '!']).next().unwrap_or("")) => "no-unresolved",
            2339 | 2551 | 2568 => "member",
            // `null.x`
            18050 if super::node_at(f, &at).and_then(|n| n.parent().filter(|p| matches!(p.kind(), Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression) && p.expression() == Some(n))).is_some() => "no-unsafe-member-access",
            c => match certain::severity(f, c, &at) {
                Some(1) => "certain",
                Some(_) => "likely",
                None => continue,
            },
        };
        let line = f.line(at.start);
        let told = off.iter().any(|(lines, name)| lines.contains(&line) && name.as_deref().is_none_or(|n| n == rule));
        let ignored = line > 1 && f.text.lines().nth(line - 2).is_some_and(|l| l.contains("@ts-ignore") || l.contains("@ts-expect-error"));
        if told || ignored {
            continue;
        }
        // Types in comments are hints, and mostly for people.
        let before = &f.text[..at.start];
        let open = before.rmatch_indices("/**").find(|(i, _)| before[i + 3..].starts_with(char::is_whitespace));
        if open.is_some_and(|(i, _)| !before[i..].contains("*/")) {
            continue;
        }
        if rule == "no-undef" {
            let asked = format!("typeof {word}");
            if dynamic || BROUGHT.contains(&word) || names.contains(&word) || f.text.contains(&asked) || words().is_global(word, script, &here) {
                continue;
            }
        }
        // `module.exports = main; module.exports.more = ..`, of which TypeScript sees the first only.
        let required = || super::node_at(f, &at).and_then(|n| n.parent()).is_some_and(|p| p.kind() == Kind::BindingElement);
        if rule == "named" && words().is_member(word) && required() {
            continue;
        }
        let severity = match rule {
            "no-undef" if script => 2,
            "member" => match severity_of_member(f, &at, matches!(d.code(), 2551 | 2568), &words()) {
                Some(s) => s,
                None => continue,
            },
            "likely" => 2,
            _ => 1,
        };
        // `undefined` is like all that starts with `un`.
        let near = d.message_args().get(1).filter(|n| *n != "undefined");
        let (code, message) = match (d.code(), near) {
            (2570, Some(n)) => (2552, format!("Cannot find name '{word}'. Did you mean '{n}'?")),
            (2570, None) => (2304, format!("Cannot find name '{word}'.")),
            (2568, _) => (2551, d.localize().replacen("may not exist", "does not exist", 1)),
            (c, _) => (c, d.localize()),
        };
        out.push(json!({"range": text::range(f.text, at.start, at.end), "severity": severity, "source": "ts", "code": code, "message": message, "data": {"certain": matches!(rule, "certain" | "no-const-assign" | "no-unsafe-member-access")}}));
    }
    for at in certain::not_made_with_new(f) {
        out.push(json!({"range": text::range(f.text, at.start, at.end), "severity": 1, "source": "ts", "code": 2351, "message": "This expression is not constructable: an arrow or async function can't be used with `new`.", "data": {"certain": true}}));
    }
    out
}
