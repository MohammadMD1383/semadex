//! What PHP and its extensions declare, as files that can be named, opened and asked about.
//!
//! PHPantom has their descriptions inside its program and answers only where a project uses them.
//! Here such a description becomes a file in the user's cache folder, and a question about a name
//! in that file is asked at a use of the name, in a document that exists only for the question.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_names::ResolvedNames;
use mago_names::resolver::NameResolver;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use mago_syntax::walker::MutWalker;
use phpantom_lsp::Backend;
use phpantom_lsp::semadex::{BuiltIn, BuiltInKind};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower_lsp_server::LanguageServer;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::{Error, ErrorCode, Result};

use crate::text::Lines;

/// More would hide the project's own symbols, and an agent asks again with a longer name.
const MOST: usize = 200;

/// The folder of the files.
static HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let cache = set("XDG_CACHE_HOME")
        .or_else(|| if cfg!(windows) { set("LOCALAPPDATA") } else { None })
        .or_else(|| Some(set("HOME").or_else(|| set("USERPROFILE"))?.join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    crate::process::strip_verbatim(cache).join("semadex").join("php-built-ins")
});

static OUTLINES: LazyLock<Mutex<HashMap<PathBuf, Arc<Vec<Declared>>>>> = LazyLock::new(Mutex::default);

#[derive(Debug)]
struct Declared {
    kind: SymbolKind,
    /// With its namespace, or the name alone of a member.
    name: String,
    is_static: bool,
    all: Range,
    at: Range,
    members: Vec<Declared>,
    /// The PHP versions that have it.
    versions: (Version, Version),
}

type Version = (u8, u8);
const ANY: (Version, Version) = ((0, 0), (u8::MAX, 0));

/// The versions that an attribute of the stubs gives, as in `#[PhpStormStubsElementAvailable('8.0', to: '8.3')]`.
fn versions(attributes: &str) -> (Version, Version) {
    let mut found = ANY;
    let Some((_, given)) = attributes.split_once("PhpStormStubsElementAvailable(") else { return found };
    for (i, part) in given.split(')').next().unwrap_or("").split(',').enumerate() {
        let (name, value) = part.split_once(':').unwrap_or((if i == 0 { "from" } else { "to" }, part));
        let value = value.trim().trim_matches(['\'', '"']);
        let (major, minor) = value.split_once('.').unwrap_or((value, "0"));
        if let (Ok(major), Ok(minor)) = (major.parse(), minor.parse()) {
            *(if name.trim() == "from" { &mut found.0 } else { &mut found.1 }) = (major, minor);
        }
    }
    found
}

fn version_of(b: &Backend) -> Version {
    let v = b.php_version();
    (v.major, v.minor)
}

impl Declared {
    fn is_in(&self, version: Version) -> bool {
        self.versions.0 <= version && version <= self.versions.1
    }

    fn short(&self) -> &str {
        self.name.rsplit('\\').next().unwrap_or(&self.name)
    }

    fn is(&self, kind: BuiltInKind) -> bool {
        match kind {
            BuiltInKind::Function => self.kind == SymbolKind::Function,
            BuiltInKind::Constant => self.kind == SymbolKind::Constant,
            BuiltInKind::Class => !matches!(self.kind, SymbolKind::Function | SymbolKind::Constant),
        }
    }

    #[allow(deprecated)]
    fn symbol(&self, version: Version) -> DocumentSymbol {
        DocumentSymbol {
            name: self.short().to_owned(),
            detail: None,
            kind: self.kind,
            tags: None,
            deprecated: None,
            range: self.all,
            selection_range: self.at,
            children: (!self.members.is_empty()).then(|| self.members.iter().filter(|m| m.is_in(version)).map(|m| m.symbol(version)).collect()),
        }
    }
}

/// Whether the file is one of those here.
pub fn is_one(uri: &str) -> bool {
    uri.parse::<Uri>().ok().and_then(|u| Some(u.to_file_path().ok()?.starts_with(&*HOME))).unwrap_or(false)
}

/// The file that describes something, written where it is missing.
fn file_of(one: &BuiltIn) -> Option<PathBuf> {
    let mut hash = DefaultHasher::new();
    one.source.hash(&mut hash);
    let folder = HOME.join(one.extension);
    let path = folder.join(format!("{}-{:08x}.php", one.extension, hash.finish() as u32));
    if !path.is_file() {
        std::fs::create_dir_all(&folder).ok()?;
        // Another engine may write the same file now.
        let new = folder.join(format!(".{}-{}", std::process::id(), one.file));
        std::fs::write(&new, one.source).and_then(|()| std::fs::rename(&new, &path)).ok()?;
    }
    Some(path)
}

fn outline(path: &Path) -> Option<Arc<Vec<Declared>>> {
    if let Some(known) = OUTLINES.lock().ok()?.get(path) {
        return Some(known.clone());
    }
    let new = Arc::new(read(&std::fs::read_to_string(path).ok()?));
    OUTLINES.lock().ok()?.insert(path.to_owned(), new.clone());
    Some(new)
}

/// Where a class, function or constant is declared, or a member of the class.
fn place(b: &Backend, one: &BuiltIn, member: Option<&str>) -> Option<(Uri, Range, SymbolKind)> {
    let path = file_of(one)?;
    let outline = outline(&path)?;
    let version = version_of(b);
    // Rather one of another version than none.
    let pick = |all: &'_ [Declared], fits: &dyn Fn(&Declared) -> bool| all.iter().position(|d| fits(d) && d.is_in(version)).or_else(|| all.iter().position(fits));
    let mut d = &outline[pick(&outline, &|d| d.is(one.kind) && d.name.eq_ignore_ascii_case(one.name.trim_start_matches('\\')))?];
    if let Some(member) = member {
        let member = member.trim_start_matches('$');
        d = &d.members[pick(&d.members, &|m| m.name.trim_start_matches('$').eq_ignore_ascii_case(member))?];
    }
    Some((Uri::from_file_path(&path).ok()?, d.at, d.kind))
}

/// Leads to the files here where PHPantom knows no file.
pub async fn definition(b: &Backend, p: DefinitionParams) -> Result<Value> {
    let at = p.text_document_position_params.clone();
    let found = b.goto_definition(p).await?;
    Ok(found.map_or_else(|| declared(b, &at, false), |f| json!(f)))
}

pub async fn type_definition(b: &Backend, p: TypeDefinitionParams) -> Result<Value> {
    let at = p.text_document_position_params.clone();
    let found = b.goto_type_definition(p).await?;
    Ok(found.map_or_else(|| declared(b, &at, true), |f| json!(f)))
}

fn declared(b: &Backend, at: &TextDocumentPositionParams, its_type: bool) -> Value {
    let found = tokio::task::block_in_place(|| {
        let (one, member) = b.built_in_at(at.text_document.uri.as_str(), at.position, its_type)?;
        place(b, &one, member.as_deref())
    });
    found.map_or(Value::Null, |(uri, range, _)| json!([{"uri": uri, "range": range}]))
}

/// Built-in symbols with the text in their name, best first.
fn named(b: &Backend, query: &str) -> Vec<Value> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let last = query.rsplit('\\').next().unwrap_or(query).to_ascii_lowercase();
    let mut all = b.built_ins_like(query);
    all.sort_by_cached_key(|x| {
        let short = x.name.rsplit('\\').next().unwrap_or(&x.name).to_ascii_lowercase();
        (short != last, !short.starts_with(&last), x.name.len(), x.name.clone())
    });
    let symbol = |x: &BuiltIn| {
        let (uri, range, kind) = place(b, x, None)?;
        let (container, name) = x.name.trim_start_matches('\\').rsplit_once('\\').unwrap_or(("", x.name.trim_start_matches('\\')));
        Some(json!({"name": name, "kind": kind, "containerName": container, "location": {"uri": uri, "range": range}}))
    };
    all.iter().take(MOST).filter_map(symbol).collect()
}

/// The project's symbols and then those of PHP.
pub async fn workspace_symbols(b: &Backend, p: WorkspaceSymbolParams) -> Result<Value> {
    let query = p.query.clone();
    let own = b.symbol(p).await?;
    let mut all = serde_json::to_value(own).ok().and_then(|v| if let Value::Array(a) = v { Some(a) } else { None }).unwrap_or_default();
    // PHPantom has some of what is built in under names that nothing can open.
    all.retain(|s: &Value| !s["location"]["uri"].as_str().is_some_and(|u| u.starts_with("phpantom-stub")));
    all.extend(tokio::task::block_in_place(|| named(b, &query)));
    Ok(Value::Array(all))
}

pub async fn type_hierarchy(b: &Backend, p: TypeHierarchyPrepareParams) -> Result<Value> {
    Ok(with_files(b, b.prepare_type_hierarchy(p).await?))
}

pub async fn supertypes(b: &Backend, p: TypeHierarchySupertypesParams) -> Result<Value> {
    Ok(with_files(b, b.supertypes(p).await?))
}

pub async fn subtypes(b: &Backend, p: TypeHierarchySubtypesParams) -> Result<Value> {
    Ok(with_files(b, b.subtypes(p).await?))
}

/// Answers a request about one of the files here.
pub async fn ask(b: &Backend, p: Value) -> Result<Value> {
    let (method, mut p) = (p["method"].as_str().unwrap_or("").to_owned(), p["params"].clone());
    if method == "callHierarchy/outgoingCalls" {
        return Ok(json!([]));
    }
    if method == "callHierarchy/incomingCalls" {
        p = json!({"textDocument": {"uri": p["item"]["uri"]}, "position": p["item"]["selectionRange"]["start"]});
    }
    let path = p["textDocument"]["uri"].as_str().and_then(|u| u.parse::<Uri>().ok()).and_then(|u| u.to_file_path().ok());
    let Some(outline) = path.as_deref().and_then(outline) else { return Ok(Value::Null) };
    if method == "textDocument/documentSymbol" {
        return Ok(json!(outline.iter().filter(|d| d.is_in(version_of(b))).map(|d| d.symbol(version_of(b))).collect::<Vec<_>>()));
    }
    if method == "textDocument/diagnostic" {
        return Ok(json!({"kind": "full", "items": []}));
    }
    if matches!(&*method, "textDocument/rename" | "textDocument/prepareRename") {
        return Err(Error { code: ErrorCode::InvalidRequest, message: "it is a part of PHP or of an extension".into(), data: None });
    }
    let Ok(at) = serde_json::from_value::<Position>(p["position"].clone()) else { return Ok(Value::Null) };
    let Some((chain, target)) = target(&outline, at) else { return Ok(Value::Null) };
    if method == "textDocument/definition" {
        return Ok(json!([{"uri": p["textDocument"]["uri"], "range": target.at}]));
    }
    if method == "textDocument/prepareCallHierarchy" {
        let is_called = matches!(target.kind, SymbolKind::Function | SymbolKind::Method);
        let item = json!([{"name": target.short(), "kind": target.kind, "uri": p["textDocument"]["uri"], "range": target.all, "selectionRange": target.at}]);
        return Ok(if is_called { item } else { Value::Null });
    }
    let (text, at) = usage(chain, target);
    static LAST: AtomicUsize = AtomicUsize::new(0);
    let Ok(uri) = Uri::from_file_path(HOME.join(format!("use-{}.php", LAST.fetch_add(1, Ordering::Relaxed)))) else { return Ok(Value::Null) };
    p["textDocument"]["uri"] = json!(uri);
    p["position"] = json!(at);
    b.did_open(DidOpenTextDocumentParams { text_document: TextDocumentItem { uri: uri.clone(), language_id: "php".into(), version: 1, text: text.clone() } }).await;
    let answer = match &*method {
        "textDocument/hover" => with(p, async |p| b.hover(p).await).await,
        "textDocument/implementation" => with(p, async |p| b.goto_implementation(p).await).await,
        "textDocument/references" => with(p, async |p| b.references(p).await).await,
        "textDocument/prepareTypeHierarchy" => with(p, async |p| type_hierarchy(b, p).await).await,
        "callHierarchy/incomingCalls" => Ok(json!(tokio::task::block_in_place(|| b.callers_of(uri.as_str(), &text, at)))),
        _ => Ok(Value::Null),
    };
    b.did_close(DidCloseTextDocumentParams { text_document: TextDocumentIdentifier { uri: uri.clone() } }).await;
    let mut answer = answer?;
    if answer.get("uri").is_some() {
        answer = json!([answer]);
    }
    if let Value::Array(all) = &mut answer {
        all.retain(|x| x["uri"] != json!(uri) && x["from"]["uri"] != json!(uri));
    }
    if let Value::Object(hover) = &mut answer
        && hover.contains_key("range")
    {
        hover.insert("range".into(), json!(target.at));
    }
    Ok(answer)
}

async fn with<P: DeserializeOwned, R: Serialize>(p: Value, ask: impl AsyncFnOnce(P) -> Result<R>) -> Result<Value> {
    let p = serde_json::from_value(p).map_err(|e| Error::invalid_params(e.to_string()))?;
    Ok(serde_json::to_value(ask(p).await?).unwrap_or_default())
}

/// What is declared at a position, and the class around it.
fn target(all: &[Declared], at: Position) -> Option<(Option<&Declared>, &Declared)> {
    let within = |r: &Range| (r.start.line, r.start.character) <= (at.line, at.character) && (at.line, at.character) <= (r.end.line, r.end.character);
    all.iter().find_map(|d| {
        let member = d.members.iter().find(|m| within(&m.at)).map(|m| (Some(d), m));
        member.or_else(|| within(&d.at).then_some((None, d)))
    })
}

/// Code that uses the symbol, and where it does.
fn usage(class: Option<&Declared>, d: &Declared) -> (String, Position) {
    let (before, after) = match (class, d.kind) {
        (Some(c), SymbolKind::Method) if d.is_static => (format!("\\{}::", c.name), "();"),
        (Some(c), SymbolKind::Method | SymbolKind::Constructor) => (format!("/** @var \\{} $x */ $x->", c.name), "();"),
        (Some(c), SymbolKind::Property) if d.is_static => (format!("\\{}::$", c.name), ";"),
        (Some(c), SymbolKind::Property) => (format!("/** @var \\{} $x */ $x->", c.name), ";"),
        (Some(c), _) => (format!("\\{}::", c.name), ";"),
        (None, SymbolKind::Function) => ("\\".to_owned(), "();"),
        (None, SymbolKind::Constant) => ("echo \\".to_owned(), ";"),
        (None, _) => ("\\".to_owned(), "::class;"),
    };
    let name = d.name.trim_start_matches('$');
    let at = before.encode_utf16().count() + name.encode_utf16().count() - d.short().trim_start_matches('$').encode_utf16().count();
    (format!("<?php\n{before}{name}{after}\n"), Position { line: 1, character: at as u32 })
}

/// Puts the files here in place of PHPantom's own names for what is built in.
fn with_files(b: &Backend, items: Option<Vec<TypeHierarchyItem>>) -> Value {
    let mut items = items.unwrap_or_default();
    for item in &mut items {
        if item.uri.as_str().starts_with("file:") {
            continue;
        }
        let name = item.data.as_ref().and_then(|d| d["fqn"].as_str()).unwrap_or(&item.name);
        if let Some((uri, at, _)) = b.built_in(BuiltInKind::Class, name.trim_start_matches('\\')).as_ref().and_then(|c| place(b, c, None)) {
            (item.uri, item.range, item.selection_range) = (uri, at, at);
        }
    }
    json!(items)
}

fn read(text: &str) -> Vec<Declared> {
    let arena = LocalArena::new();
    let file = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
    let program = parse_file(&arena, &file);
    let names = NameResolver::new(&arena).resolve(program);
    let mut reader = Reader { text, lines: Lines::new(text), names: &names, found: Vec::new() };
    reader.walk_program(program, &mut ());
    reader.found
}

struct Reader<'a, 'arena> {
    text: &'a str,
    lines: Lines<'a>,
    names: &'a ResolvedNames<'arena>,
    found: Vec<Declared>,
}

fn text_of(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl<'arena> Reader<'_, 'arena> {
    fn range(&self, s: Span) -> Range {
        Range { start: self.lines.position(s.start.offset as usize), end: self.lines.position(s.end.offset as usize) }
    }

    fn one(&self, kind: SymbolKind, name: String, all: &impl HasSpan, at: &impl HasSpan) -> Declared {
        let before = self.text.get(all.span().start.offset as usize..at.span().start.offset as usize).unwrap_or("");
        Declared { kind, name, is_static: false, all: self.range(all.span()), at: self.range(at.span()), members: Vec::new(), versions: versions(before) }
    }

    fn full(&self, name: &LocalIdentifier<'arena>) -> String {
        self.names.resolve(&name.span().start).map(text_of).unwrap_or_default().trim_start_matches('\\').to_owned()
    }

    fn class(&mut self, kind: SymbolKind, name: &LocalIdentifier<'arena>, all: &impl HasSpan, members: &Sequence<'arena, ClassLikeMember<'arena>>) {
        let mut class = self.one(kind, self.full(name), all, name);
        let is_static = |list: &Sequence<Modifier>| list.iter().any(|m| matches!(m, Modifier::Static(_)));
        for member in members.iter() {
            match member {
                ClassLikeMember::TraitUse(_) => {}
                ClassLikeMember::Constant(c) => {
                    class.members.extend(c.items.iter().map(|i| self.one(SymbolKind::Constant, text_of(i.name.value), c, &i.name)));
                }
                ClassLikeMember::EnumCase(c) => {
                    let name = match &c.item {
                        EnumCaseItem::Unit(u) => &u.name,
                        EnumCaseItem::Backed(b) => &b.name,
                    };
                    class.members.push(self.one(SymbolKind::EnumMember, text_of(name.value), c, name));
                }
                ClassLikeMember::Property(p) => {
                    let (list, items): (_, Vec<_>) = match p {
                        Property::Plain(p) => (&p.modifiers, p.items.iter().collect()),
                        Property::Hooked(p) => (&p.modifiers, vec![&p.item]),
                    };
                    for i in items {
                        let v = match i {
                            PropertyItem::Abstract(i) => &i.variable,
                            PropertyItem::Concrete(i) => &i.variable,
                        };
                        let one = self.one(SymbolKind::Property, text_of(v.name), p, v);
                        class.members.push(Declared { is_static: is_static(list), ..one });
                    }
                }
                ClassLikeMember::Method(m) => {
                    let one = self.one(SymbolKind::Method, text_of(m.name.value), m, &m.name);
                    class.members.push(Declared { is_static: is_static(&m.modifiers), ..one });
                }
            }
        }
        self.found.push(class);
    }
}

impl<'arena> MutWalker<'arena, 'arena, ()> for Reader<'_, 'arena> {
    fn walk_class(&mut self, c: &'arena class_like::Class<'arena>, _: &mut ()) {
        self.class(SymbolKind::Class, &c.name, c, &c.members);
    }

    fn walk_interface(&mut self, c: &'arena Interface<'arena>, _: &mut ()) {
        self.class(SymbolKind::Interface, &c.name, c, &c.members);
    }

    fn walk_trait(&mut self, c: &'arena Trait<'arena>, _: &mut ()) {
        self.class(SymbolKind::Class, &c.name, c, &c.members);
    }

    fn walk_enum(&mut self, c: &'arena Enum<'arena>, _: &mut ()) {
        self.class(SymbolKind::Enum, &c.name, c, &c.members);
    }

    fn walk_function(&mut self, f: &'arena function_like::function::Function<'arena>, _: &mut ()) {
        self.found.push(self.one(SymbolKind::Function, self.full(&f.name), f, &f.name));
    }

    fn walk_constant(&mut self, c: &'arena Constant<'arena>, _: &mut ()) {
        for i in c.items.iter() {
            self.found.push(self.one(SymbolKind::Constant, self.full(&i.name), c, &i.name));
        }
    }

    fn walk_function_call(&mut self, c: &'arena FunctionCall<'arena>, _: &mut ()) {
        if let Expression::Identifier(i) = c.function
            && i.last_segment().eq_ignore_ascii_case(b"define")
            && let Some(Expression::Literal(literal::Literal::String(s))) = c.argument_list.arguments.iter().next().map(|a| a.value())
            && let Some(name) = s.value
        {
            let name = text_of(name).replace("\\\\", "\\").trim_start_matches('\\').to_owned();
            // Without the quotes.
            let (all, mut at) = (self.range(c.span()), self.range(s.span()));
            at.start.character += 1;
            at.end.character -= 1;
            self.found.push(Declared { kind: SymbolKind::Constant, name, is_static: false, all, at, members: Vec::new(), versions: ANY });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "<?php\nnamespace A {\n    interface I { const X = 1; public static function make(): I; public int $p { get; } }\n    function f() {}\n}\nnamespace {\n    define('Y', 2);\n    const Z = 3;\n}\n";

    #[test]
    fn finds_what_a_file_declares() {
        let all = read(T);
        let names: Vec<_> = all.iter().flat_map(|d| std::iter::once(&d.name).chain(d.members.iter().map(|m| &m.name))).map(String::as_str).collect();
        assert_eq!(names, ["A\\I", "X", "make", "$p", "A\\f", "Y", "Z"]);
        let y = &all[2];
        assert_eq!((y.at.start.character, y.at.end.character), (12, 13));
    }

    #[test]
    fn a_use_stands_for_the_declaration() {
        let all = read(T);
        let used = |at: Position| {
            let (class, d) = target(&all, at).unwrap();
            let (text, at) = usage(class, d);
            let line = text.lines().nth(1).unwrap().to_owned();
            (line.clone(), line[at.character as usize..].to_owned())
        };
        let of = |i: usize, m: Option<usize>| m.map_or(all[i].at.start, |m| all[i].members[m].at.start);
        assert_eq!(used(of(0, None)), ("\\A\\I::class;".into(), "I::class;".into()));
        assert_eq!(used(of(0, Some(1))), ("\\A\\I::make();".into(), "make();".into()));
        assert_eq!(used(of(0, Some(2))), ("/** @var \\A\\I $x */ $x->p;".into(), "p;".into()));
        assert_eq!(used(of(1, None)), ("\\A\\f();".into(), "f();".into()));
        assert_eq!(used(of(2, None)), ("echo \\Y;".into(), "Y;".into()));
    }
}
