//! rust-analyzer, started only for what the index can't do: refactorings and macro expansion.
//!
//! It holds its analysis of the project in memory, one to three gigabytes of it, so it is
//! stopped soon after the last question.

use crate::builds;
use crate::cargo::{self, Settings};
use crate::child::{Answer, Server, failure};
use crate::text;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use syn::spanned::Spanned;
use syn::visit::Visit;

pub const IDLE: Duration = Duration::from_secs(90);
const LOAD: Duration = Duration::from_secs(50);
const LIMIT: Duration = Duration::from_secs(45);

/// Assists that make something new, which the agent may want to name.
const NAMING: [&str; 9] = [
    "extract_variable",
    "extract_constant",
    "extract_static",
    "extract_function",
    "extract_module",
    "extract_type_alias",
    "extract_struct_from_enum_variant",
    "generate_fn_type_alias_named",
    "generate_fn_type_alias_unnamed",
];

/// Assists that are left out: the compiler knows unused imports better, and the others mostly break the
/// code around them, only change comments about it, or leave a blank for a person to fill in.
const LEFT_OUT: [&str; 6] = [
    "remove_unused_imports",
    "convert_from_to_tryfrom",
    "extract_static",
    "generate_trait_impl",
    "replace_let_with_if_let",
    "wrap_unwrap_cfg_attr",
];

struct Running {
    server: Server,
    workspace: PathBuf,
    /// Version and text of the documents it has open.
    open: HashMap<PathBuf, (i64, String)>,
    ready: bool,
    used: Instant,
}

pub struct Analyzer {
    program: PathBuf,
    running: Option<Running>,
}

impl Analyzer {
    pub fn new(program: PathBuf) -> Analyzer {
        Analyzer { program, running: None }
    }

    pub fn stop_idle(&mut self) {
        if self.running.as_ref().is_some_and(|r| r.used.elapsed() > IDLE || !r.server.alive()) {
            self.running = None;
        }
    }

    pub fn stop(&mut self) {
        self.running = None;
    }

    pub fn files_changed(&self, changes: &Value) {
        if let Some(r) = &self.running {
            r.server.notify("workspace/didChangeWatchedFiles", changes.clone());
        }
    }

    fn start(&self, workspace: &Path, settings: &Settings) -> Result<Running, Value> {
        let mut c = cargo::command(self.program.to_str().unwrap_or("rust-analyzer"));
        c.current_dir(workspace);
        let server = Server::start("rust-analyzer", c, |_, _| {}).map_err(|e| failure(format!("could not start rust-analyzer: {e}")))?;
        // If memory runs out, this process is the one to go.
        let _ = std::fs::write(format!("/proc/{}/oom_score_adj", server.pid()), "1000");
        let features = if settings.all_features { json!("all") } else { json!(settings.features) };
        let mut cargo = json!({"features": features, "noDefaultFeatures": settings.no_default_features});
        if let Some(t) = &settings.target {
            cargo["target"] = json!(t);
        }
        if let Some(src) = missing_sysroot_source(workspace) {
            cargo["sysrootSrc"] = json!(src);
        }
        let uri = text::uri(workspace);
        server.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": uri,
                "workspaceFolders": [{"uri": uri, "name": "root"}],
                "initializationOptions": {
                    "cachePriming": {"enable": false},
                    "cargo": cargo,
                    "checkOnSave": false,
                    "files": {"watcher": "client"},
                    "lens": {"enable": false},
                    "linkedProjects": [workspace.join("Cargo.toml")],
                    "numThreads": 2,
                    "procMacro": {"processes": 1},
                },
                "capabilities": {
                    "experimental": {"serverStatusNotification": true, "snippetTextEdit": true},
                    "window": {"workDoneProgress": true},
                    "workspace": {
                        "didChangeWatchedFiles": {"dynamicRegistration": true},
                        "workspaceEdit": {"documentChanges": true, "resourceOperations": ["create", "rename", "delete"]},
                    },
                    "textDocument": {
                        "codeAction": {
                            "codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor", "source"]}},
                            "dataSupport": true,
                            "resolveSupport": {"properties": ["edit"]},
                        },
                        "rename": {"prepareSupport": true},
                    },
                },
            }),
            LIMIT,
        )?;
        server.notify("initialized", json!({}));
        Ok(Running { server, workspace: workspace.to_owned(), open: HashMap::new(), ready: false, used: Instant::now() })
    }

    /// The server with the file open in it, started if needed.
    fn with(&mut self, workspace: &Path, settings: impl FnOnce() -> Settings, file: &Path, content: &str) -> Result<&mut Running, Value> {
        if self.running.as_ref().is_none_or(|r| !r.server.alive() || r.workspace != workspace) {
            self.running = None;
            self.running = Some(self.start(workspace, &settings())?);
        }
        let r = self.running.as_mut().expect("just started");
        r.used = Instant::now();
        if !r.ready {
            if !r.server.wait_quiescent(LOAD) {
                return Err(if r.server.alive() {
                    failure("rust-analyzer is still loading the project; ask again in a moment")
                } else {
                    failure("rust-analyzer stopped while loading the project, most likely because memory ran out")
                });
            }
            r.ready = true;
        }
        let uri = text::uri(file);
        match r.open.get_mut(file) {
            Some((_, old)) if old == content => {}
            Some((version, old)) => {
                *version += 1;
                content.clone_into(old);
                let d = json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": content}]});
                r.server.notify("textDocument/didChange", d);
            }
            None => {
                let d = json!({"textDocument": {"uri": uri, "languageId": "rust", "version": 1, "text": content}});
                r.server.notify("textDocument/didOpen", d);
                r.open.insert(file.to_owned(), (1, content.to_owned()));
            }
        }
        Ok(r)
    }

    pub fn ask(
        &mut self,
        workspace: &Path,
        settings: impl FnOnce() -> Settings,
        file: &Path,
        content: &str,
        method: &str,
        params: Value,
    ) -> Answer {
        let r = self.with(workspace, settings, file, content)?;
        let a = r.server.request_settled(method, params, LIMIT);
        r.used = Instant::now();
        a.map(plain_edits)
    }

    /// Code actions, each with the change it makes or with what `resolve` needs.
    pub fn actions(
        &mut self,
        workspace: &Path,
        settings: impl FnOnce() -> Settings,
        file: &Path,
        content: &str,
        params: &Value,
    ) -> Result<Vec<Value>, Value> {
        let r = self.with(workspace, settings, file, content)?;
        let ask = json!({"textDocument": params["textDocument"], "range": params["range"], "context": {"diagnostics": [], "only": params["context"]["only"]}});
        let found = r.server.request_settled("textDocument/codeAction", ask, LIMIT)?;
        let mut out = Vec::new();
        for a in found.as_array().into_iter().flatten() {
            let id = a["data"]["id"].as_str().unwrap_or("").split(':').next().unwrap_or("").to_owned();
            if LEFT_OUT.contains(&id.as_str()) {
                continue;
            }
            let here = |k: &str| text::offset(content, &params["range"][k]);
            if id == "extract_module" && !can_be_module(content.get(here("start")..here("end")).unwrap_or("")) {
                continue;
            }
            let mut mine =
                json!({"title": a["title"], "kind": a["kind"], "data": {"analyzer": a, "id": id, "file": params["textDocument"]["uri"]}});
            if a.get("group").is_some() {
                mine["group"] = a["group"].clone();
            }
            if id == OVERRIDE {
                mine["title"] = json!("Override default members of the trait: --name \"size_hint, count\" takes these");
                mine["data"]["newName"] = json!("");
            }
            if NAMING.contains(&id.as_str())
                && let Ok(full) = r.server.request_settled("codeAction/resolve", a.clone(), LIMIT)
                && let Some(name) = made_name(&full["edit"])
            {
                if id == "extract_constant" && !is_constant(&full["edit"]) {
                    continue;
                }
                mine["data"]["newName"] = json!(name);
            }
            out.push(mine);
        }
        r.used = Instant::now();
        Ok(out)
    }

    /// The edit of an action from `actions`, with the name the agent chose.
    pub fn resolve(&mut self, workspace: &Path, settings: impl FnOnce() -> Settings, file: &Path, content: &str, action: &Value) -> Answer {
        let r = self.with(workspace, settings, file, content)?;
        let full = r.server.request_settled("codeAction/resolve", action["data"]["analyzer"].clone(), LIMIT)?;
        r.used = Instant::now();
        let mut edit = full["edit"].clone();
        if edit.is_null() {
            return Err(failure("rust-analyzer made no change for this"));
        }
        let old = made_name(&edit);
        edit = plain_edits(edit);
        if !content.contains("[const]") {
            // The standard library's own way to declare what works at compile time, which only it may use.
            for e in edit["documentChanges"].as_array_mut().into_iter().flatten().flat_map(|c| c["edits"].as_array_mut()).flatten() {
                if let Value::String(t) = &mut e["newText"]
                    && t.contains("[const]")
                {
                    *t = t.replace("[const] ", "");
                    for path in ["core::marker::Destruct", "std::marker::Destruct", "Destruct"] {
                        *t = t.replace(&format!(" + {path}"), "").replace(&format!(": {path}"), ": Sized");
                    }
                }
            }
        }
        let wanted = action["data"]["newName"].as_str();
        if action["data"]["id"] == json!(OVERRIDE) {
            let changes = edit["documentChanges"].as_array_mut().into_iter().flatten();
            for t in changes.flat_map(|c| c["edits"].as_array_mut()).flatten().filter_map(|e| e.get_mut("newText")) {
                *t = json!(
                    chosen(t.as_str().unwrap_or(""), wanted.unwrap_or(""), action["data"]["library"] == json!(true)).map_err(failure)?
                );
            }
        }
        if action["data"]["id"] == json!(OVERRIDE) || action["data"]["id"] == json!("add_impl_missing_members") {
            for e in edit["documentChanges"].as_array_mut().into_iter().flatten().flat_map(|c| c["edits"].as_array_mut()).flatten() {
                let taken = generics_around(content, text::offset(content, &e["range"]["start"]));
                if let Value::String(t) = &mut e["newText"] {
                    *t = with_own_generics(t, &taken);
                }
            }
        }
        if action["data"]["id"] != json!(OVERRIDE)
            && let (Some(old), Some(new)) = (old, wanted)
            && old != new
        {
            if !is_name(new) {
                return Err(failure(format!("`{new}` is not a name in Rust")));
            }
            for change in edit["documentChanges"].as_array_mut().into_iter().flatten() {
                let Some(f) = change["textDocument"]["uri"].as_str().and_then(text::path_of) else { continue };
                // A file that is still to be made has no text.
                let old_text = if f == file { content.to_owned() } else { std::fs::read_to_string(&f).unwrap_or_default() };
                if let Some(edits) = change["edits"].as_array_mut() {
                    rename_made(edits, &old_text, &old, new, action["data"]["id"] == json!("extract_function"));
                }
            }
        }
        let mut out = action.clone();
        out["edit"] = edit;
        Ok(out)
    }
}

pub const OVERRIDE: &str = "add_impl_default_members";
/// Default members that are written without being asked for by name.
const FEW: usize = 8;

/// Of the default members in an edit those that are named, or all if there are few. The code of a library reaches what
/// is private there, so only the heads of its functions are taken.
fn chosen(edit: &str, names: &str, library: bool) -> Result<String, String> {
    const HEAD: &str = "impl T {";
    // What is around the members may close the block or open it.
    let trimmed = edit.trim();
    let (before, inner) = trimmed.strip_prefix('{').map_or(("", trimmed), |i| ("{", i));
    let (inner, after) = if before.is_empty() { (inner, "") } else { (inner.strip_suffix('}').unwrap_or(inner), "\n}") };
    let code = format!("{HEAD}{inner}\n}}");
    let Ok(parsed) = syn::parse_str::<syn::ItemImpl>(&code) else { return Ok(edit.to_owned()) };
    let name = |i: &syn::ImplItem| match i {
        syn::ImplItem::Fn(f) => f.sig.ident.to_string(),
        syn::ImplItem::Const(c) => c.ident.to_string(),
        syn::ImplItem::Type(t) => t.ident.to_string(),
        _ => String::new(),
    };
    let all: Vec<String> = parsed.items.iter().map(name).collect();
    let wanted: Vec<&str> = names.split([',', ' ']).filter(|n| !n.is_empty()).collect();
    if wanted.is_empty() && all.len() > FEW {
        return Err(format!("this would write {} members; name those you want with --name: {}", all.len(), all.join(", ")));
    }
    if let Some(n) = wanted.iter().find(|n| !all.iter().any(|a| a == *n)) {
        return Err(format!("the trait has no default member `{n}` that is left to write; there are: {}", all.join(", ")));
    }
    let taken: Vec<String> = parsed
        .items
        .iter()
        .zip(&all)
        .filter(|(_, n)| wanted.is_empty() || wanted.contains(&n.as_str()))
        .map(|(i, _)| match i {
            syn::ImplItem::Fn(f) if library => {
                let open = if f.sig.generics.where_clause.is_some() { "\n    {" } else { " {" };
                format!("{}{open}\n        todo!()\n    }}", &code[f.sig.span().byte_range()])
            }
            i => code[i.span().byte_range()].to_owned(),
        })
        .collect();
    let start = &edit[..edit.len() - edit.trim_start().len()];
    let end = &edit[edit.trim_end().len()..];
    Ok(format!("{start}{before}{}{}{after}{end}", if before.is_empty() { "" } else { "\n    " }, taken.join("\n\n    ")))
}

/// Where the trait of the `impl` around a place is named.
pub fn trait_around(content: &str, at: usize) -> Option<usize> {
    impl_around(content, at)?.trait_?.0.segments.last().map(|s| s.ident.span().byte_range().start)
}

fn generics_around(content: &str, at: usize) -> Vec<String> {
    let i = impl_around(content, at);
    i.iter().flat_map(|i| i.generics.type_params()).map(|p| p.ident.to_string()).collect()
}

fn impl_around(content: &str, at: usize) -> Option<syn::ItemImpl> {
    struct Around(usize, Option<syn::ItemImpl>);
    impl<'a> Visit<'a> for Around {
        fn visit_item_impl(&mut self, i: &'a syn::ItemImpl) {
            if (i.span().byte_range().start..=i.span().byte_range().end).contains(&self.0) {
                self.1 = Some(i.clone());
            }
            syn::visit::visit_item_impl(self, i);
        }
    }
    let file = syn::parse_file(content).ok()?;
    let mut around = Around(at, None);
    around.visit_file(&file);
    around.1
}

/// Functions of a trait whose type parameters are called like those of the `impl` they are written into, as in
/// `impl<F> Iterator for Own<F> { fn map<B, F>(…) }`, get others.
fn with_own_generics(edit: &str, taken: &[String]) -> String {
    const HEAD: &str = "impl T {";
    let trimmed = edit.trim();
    let inner = trimmed.strip_prefix('{').map_or(trimmed, |i| i.strip_suffix('}').unwrap_or(i));
    let shift = inner.as_ptr() as usize - edit.as_ptr() as usize;
    let code = format!("{HEAD}{inner}\n}}");
    let Ok(parsed) = syn::parse_str::<syn::ItemImpl>(&code) else { return edit.to_owned() };
    let mut out = edit.to_owned();
    for f in parsed.items.iter().rev().filter_map(|i| if let syn::ImplItem::Fn(f) = i { Some(f) } else { None }) {
        let at = f.span().byte_range();
        let mut new = code[at.clone()].to_owned();
        for name in f.sig.generics.type_params().map(|p| p.ident.to_string()).filter(|n| taken.contains(n)) {
            let other = (2..).map(|n| format!("{name}{n}")).find(|o| !taken.contains(o) && builds::names(&new, o).is_empty());
            for i in builds::names(&new, &name).into_iter().rev() {
                new.replace_range(i..i + name.len(), other.as_deref().unwrap_or(&name));
            }
        }
        out.replace_range(at.start - HEAD.len() + shift..at.end - HEAD.len() + shift, &new);
    }
    out
}

pub fn is_name(s: &str) -> bool {
    let s = s.strip_prefix("r#").unwrap_or(s);
    !s.is_empty() && !s.starts_with(|c: char| c.is_numeric()) && s.chars().all(text::is_name_char)
}

/// rust-analyzer reads the standard library's source, which a project's own toolchain may lack.
fn missing_sysroot_source(workspace: &Path) -> Option<PathBuf> {
    match library_of(cargo::command("rustc").current_dir(workspace)) {
        Some(_) => None,
        None => library().map(Path::to_owned),
    }
}

fn library_of(rustc: &mut std::process::Command) -> Option<PathBuf> {
    let o = rustc.args(["--print", "sysroot"]).stderr(std::process::Stdio::null()).output().ok()?;
    let l = Path::new(String::from_utf8(o.stdout).ok()?.trim()).join("lib/rustlib/src/rust/library");
    l.join("std").is_dir().then_some(l)
}

/// Source of the standard library that the index was made from.
pub fn library() -> Option<&'static Path> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND.get_or_init(|| library_of(cargo::command("rustup").args(["run", crate::TOOLCHAIN, "rustc"]))).as_deref()
}

/// Gives what a refactoring made another name.
fn rename_made(edits: &mut [Value], content: &str, old: &str, new: &str, function: bool) {
    let span = |e: &Value| (text::offset(content, &e["range"]["start"]), text::offset(content, &e["range"]["end"]));
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&i| span(&edits[i]));
    // The edits may cut the code anywhere, so what stands around a name is seen in the whole new text.
    let mut whole = String::with_capacity(content.len());
    let mut starts = vec![0; edits.len()];
    let mut done = 0;
    for i in order {
        let (from, to) = span(&edits[i]);
        whole.push_str(content.get(done..from).unwrap_or(""));
        starts[i] = whole.len();
        whole.push_str(edits[i]["newText"].as_str().unwrap_or(""));
        done = to;
    }
    whole.push_str(content.get(done..).unwrap_or(""));
    // `S { a }` says both what the field is called and what is in it.
    let short = short_fields(&whole);
    // What the new variable stands for is code that was there before.
    let declared = whole.match_indices(old).map(|(i, _)| i).find(|&i| {
        ["let ", "let mut ", "const ", "type "].iter().any(|w| whole[..i].ends_with(w))
            && edits.iter().zip(&starts).any(|(e, s)| (*s..=s + e["newText"].as_str().unwrap_or("").len()).contains(&i))
    });
    let moved = declared.filter(|_| !function).map(|i| i + old.len()..i + statement(&whole[i..]));
    for (e, start) in edits.iter_mut().zip(starts) {
        let (from, to) = span(e);
        // `a: value` becomes `a` when the new variable is called like the field.
        let field = content.get(from..to).is_some_and(|t| t.contains(&format!("{old}: ")));
        let Some(Value::String(t)) = e.get_mut("newText") else { continue };
        let is = |i: &usize| is_made(&whole, start + i, start, old, function) && !moved.as_ref().is_some_and(|m| m.contains(&(start + i)));
        let at: Vec<usize> = t.match_indices(old).map(|(i, _)| i).filter(is).collect();
        for i in at.into_iter().rev() {
            let end = i + old.len();
            let (before, after) = (whole[..start + i].trim_end(), whole[start + end..].trim_start());
            if short.contains(&(start + i)) || (field && before.ends_with(['{', ',']) && after.starts_with([',', '}'])) {
                t.insert_str(end, &format!(": {new}"));
            } else {
                t.replace_range(i..end, new);
            }
        }
    }
}

/// Where fields get the variable of the same name.
fn short_fields(code: &str) -> Vec<usize> {
    #[derive(Default)]
    struct Fields(Vec<usize>);
    impl<'a> syn::visit::Visit<'a> for Fields {
        fn visit_field_value(&mut self, f: &'a syn::FieldValue) {
            if f.colon_token.is_none() {
                self.0.push(syn::spanned::Spanned::span(&f.member).byte_range().start);
            }
            syn::visit::visit_field_value(self, f);
        }
    }
    let mut found = Fields::default();
    if let Ok(f) = syn::parse_file(code) {
        syn::visit::visit_file(&mut found, &f);
    }
    found.0
}

/// Whether this is a list of items, and moving them would leave no files of modules behind.
fn can_be_module(items: &str) -> bool {
    syn::parse_file(items).is_ok_and(|f| !f.items.is_empty())
        && !items.lines().any(|l| l.trim_end().ends_with(';') && l.split_whitespace().rev().nth(1) == Some("mod"))
}

/// rust-analyzer also offers constants for values that only exist while the program runs.
fn is_constant(edit: &Value) -> bool {
    match edit {
        Value::String(t) => {
            let text = plain(t).0;
            let Some(i) = text.find("const ") else { return true };
            let value = &text[i..i + statement(&text[i..])];
            let mut words = value.split(|c: char| !text::is_name_char(c));
            !words.any(|w| ["self", "continue", "break", "return", "await"].contains(&w))
        }
        Value::Array(a) => a.iter().all(is_constant),
        Value::Object(o) => o.values().all(is_constant),
        _ => true,
    }
}

/// Length of a statement, up to the `;` that ends it.
fn statement(t: &str) -> usize {
    let (mut depth, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in t.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ';' if depth == 0 => return i,
            _ => {}
        }
    }
    t.len()
}

/// Whether a mention of a made-up name is that name, and not code that was moved along.
/// Quotes are counted from `from` on.
fn is_made(t: &str, i: usize, from: usize, name: &str, function: bool) -> bool {
    let (before, after) = (&t[..i], &t[i + name.len()..]);
    if before.ends_with(text::is_name_char) || after.starts_with(text::is_name_char) {
        return false;
    }
    // These two occur nowhere else.
    if name.starts_with("fun_name") || name.starts_with("modname") {
        return true;
    }
    if function {
        let own = before.ends_with("self.") || before.ends_with("Self::");
        return after.starts_with(['(', '<']) && (own || !before.ends_with(['.', ':']));
    }
    let member = (before.ends_with('.') && !before.ends_with("..")) || before.ends_with("::");
    let called = after.starts_with(['(', '!']) || after.starts_with("::");
    let mut quoted = false;
    let mut escaped = false;
    for c in t[from..i].chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ => {}
        }
    }
    !member && !called && !quoted
}

/// Turns snippets into plain text.
fn plain_edits(mut v: Value) -> Value {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(o) => {
                if o.shift_remove("insertTextFormat").is_some_and(|f| f == json!(2))
                    && let Some(Value::String(t)) = o.get_mut("newText")
                {
                    *t = plain(t).0;
                }
                if let Some(Value::String(t)) = o.get_mut("newText") {
                    *t = stable_atomics(t);
                }
                o.values_mut().for_each(walk);
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut v);
    text::normalize_uris(&mut v);
    v
}

/// `AtomicBool` stands for `Atomic<bool>`, which only a nightly compiler takes.
fn stable_atomics(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(i) = rest.find("Atomic<") {
        let (before, after) = rest.split_at(i);
        out.push_str(before);
        let kind = after["Atomic<".len()..].split('>').next().unwrap_or("");
        let whole = "Atomic<".len() + kind.len() + 1;
        let known = ["bool", "usize", "isize", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64"].contains(&kind);
        let own = !before.ends_with(text::is_name_char) && after.len() >= whole;
        rest = if own && known {
            out.push_str("Atomic");
            out.push_str(&kind[..1].to_uppercase());
            out.push_str(&kind[1..]);
            &after[whole..]
        } else {
            out.push_str("Atomic<");
            &after["Atomic<".len()..]
        };
    }
    out + rest
}

/// The name a refactoring made up. The snippet has a stop there, so that people can type another.
fn made_name(edit: &Value) -> Option<String> {
    fn walk(v: &Value, names: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                if o.get("insertTextFormat") == Some(&json!(2))
                    && let Some(t) = o.get("newText").and_then(Value::as_str)
                {
                    names.extend(plain(t).1);
                }
                o.values().for_each(|v| walk(v, names));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, names)),
            _ => {}
        }
    }
    let mut names = Vec::new();
    walk(edit, &mut names);
    let keywords: HashSet<&str> = ["fn", "let", "pub", "mod", "const", "static", "struct", "type", "impl", "self", "todo", "_"].into();
    names.into_iter().find(|n| is_name(n) && !keywords.contains(n.as_str()))
}

/// A snippet without its stops, and the names that stand at them.
fn plain(snippet: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(snippet.len());
    let mut stops = Vec::new();
    let mut open = 0;
    let mut rest = snippet;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        match c {
            '\\' if after.starts_with(['$', '}', '\\']) => {
                out.push_str(&after[..1]);
                rest = &after[1..];
            }
            '$' if after.starts_with(|c: char| c.is_ascii_digit()) => {
                stops.push(out.len());
                rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
            }
            '$' if after.starts_with('{') => {
                stops.push(out.len());
                let inner = after[1..].trim_start_matches(|c: char| c.is_ascii_digit());
                match inner.strip_prefix(':') {
                    Some(r) => {
                        open += 1;
                        rest = r;
                    }
                    None => rest = inner.strip_prefix('}').unwrap_or(inner),
                }
            }
            '}' if open > 0 => {
                open -= 1;
                rest = after;
            }
            c => {
                out.push(c);
                rest = after;
            }
        }
    }
    let names = stops
        .iter()
        .map(|&i| out[i..].chars().take_while(|c| text::is_name_char(*c)).collect::<String>())
        .filter(|n| !n.is_empty())
        .collect();
    (out, names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_get_type_parameters_of_their_own() {
        let taken = generics_around("struct A<F>(F);\nimpl<I, F> T for A<F> {\n}", 38);
        assert_eq!(taken, ["I", "F"]);
        let edit = "\n\n    fn a<B, F>(self, f: F) -> M<Self, F> where F: FnMut(B) {\n        todo!()\n    }\n\n    fn b(&self) {}";
        assert_eq!(
            with_own_generics(edit, &taken),
            "\n\n    fn a<B, F2>(self, f: F2) -> M<Self, F2> where F2: FnMut(B) {\n        todo!()\n    }\n\n    fn b(&self) {}"
        );
        assert_eq!(with_own_generics("{\n    fn b<F>(f: F);\n}", &taken), "{\n    fn b<F>(f: F);\n}");
        assert_eq!(with_own_generics("{\n    fn b<F>(f: F) {}\n}", &taken), "{\n    fn b<F2>(f: F2) {}\n}");
    }

    #[test]
    fn members_are_chosen_by_name() {
        let edit = "\n\n    #[inline]\n    fn a(&self) -> u32 {\n        private()\n    }\n\n    fn b(&self) {}";
        assert_eq!(chosen(edit, "a", true).unwrap(), "\n\n    fn a(&self) -> u32 {\n        todo!()\n    }");
        assert_eq!(chosen(edit, "", false).unwrap(), edit);
        assert_eq!(chosen("{\n    fn b(&self) {}\n}", "b", false).unwrap(), "{\n    fn b(&self) {}\n}");
        assert!(chosen(edit, "c", false).unwrap_err().ends_with("there are: a, b"));
    }

    #[test]
    fn snippets_lose_their_stops() {
        for (s, t, n) in [
            ("let $0len = a.len();", "let len = a.len();", vec!["len"]),
            ("fn ${0:fun_name}() { x(\\$y) \\}", "fn fun_name() { x($y) }", vec!["fun_name"]),
            ("a${1}b$2", "ab", vec!["b"]),
            ("m { ${0:todo!()} }", "m { todo!() }", vec!["todo"]),
        ] {
            assert_eq!(plain(s), (t.to_owned(), n.iter().map(|s| s.to_string()).collect()), "{s}");
        }
    }

    #[test]
    fn atomics_get_the_names_that_every_compiler_knows() {
        let t = "a: &std::sync::atomic::Atomic<bool>, b: Arc<Atomic<usize>>, c: MyAtomic<u8>, d: Atomic<*mut T>";
        assert_eq!(stable_atomics(t), "a: &std::sync::atomic::AtomicBool, b: Arc<AtomicUsize>, c: MyAtomic<u8>, d: Atomic<*mut T>");
    }

    #[test]
    fn only_snippets_are_changed() {
        let e = json!({"edits": [{"newText": "$0a", "insertTextFormat": 2}, {"newText": "$0b"}]});
        assert_eq!(made_name(&e).as_deref(), Some("a"));
        assert_eq!(plain_edits(e), json!({"edits": [{"newText": "a"}, {"newText": "$0b"}]}));
    }

    #[test]
    fn code_that_was_moved_keeps_its_names() {
        let t = "let replace = \"replace \\\" replace\".replace(replace::x, 0..replace); use(replace)";
        let made: Vec<usize> = t.match_indices("replace").map(|(i, _)| i).filter(|&i| is_made(t, i, 0, "replace", false)).collect();
        assert_eq!(made, [4, t.find("..replace").unwrap() + 2, t.rfind("replace").unwrap()]);
        assert!(is_made("self.fun_name()", 5, 0, "fun_name", false));
        let t = "let len = self.len(); fn len(&self) { self.x.len() }";
        let made: Vec<usize> = t.match_indices("len").map(|(i, _)| i).filter(|&i| is_made(t, i, 0, "len", true)).collect();
        assert_eq!(made, [15, 25]);
    }

    #[test]
    fn edits_that_cut_a_name_off_its_dot() {
        let at = |a: u32, b: u32| json!({"start": {"line": 0, "character": a}, "end": {"line": 0, "character": b}});
        let mut e = [
            json!({"range": at(2, 6), "newText": "trim()"}),
            json!({"range": at(0, 0), "newText": "let trim = "}),
            json!({"range": at(9, 10), "newText": "trim"}),
        ];
        rename_made(&mut e, "s.skip();x", "trim", "new", false);
        let texts: Vec<&str> = e.iter().map(|e| e["newText"].as_str().unwrap()).collect();
        assert_eq!(texts, ["trim()", "let new = ", "new"]);
    }

    #[test]
    fn a_variable_called_like_the_field_it_was_made_for() {
        let at = |a: u32, b: u32| json!({"start": {"line": 0, "character": a}, "end": {"line": 0, "character": b}});
        let mut e = [json!({"range": at(0, 0), "newText": "let child = fix(child);"}), json!({"range": at(2, 20), "newText": "child}"})];
        rename_made(&mut e, "L{child: fix(child)}", "child", "new", false);
        assert_eq!(e[0]["newText"], "let new = fix(child);");
        assert_eq!(e[1]["newText"], "child: new}");
    }

    #[test]
    fn only_constants_become_constants() {
        for (t, ok) in [("const $0A: u8 = 1 + 2;", true), ("const $0A: u8 = self.a;\nx", false), ("const $0A: u8 = 1; self", true)] {
            assert_eq!(is_constant(&json!({"newText": t})), ok, "{t}");
        }
        assert!(!can_be_module("mod a;") && !can_be_module("fn x() {}\npub(crate) mod b;") && can_be_module("mod a { fn b() {} }"));
        assert!(!can_be_module("a.b(c)") && !can_be_module(""));
    }

    #[test]
    fn names_are_checked() {
        for (n, ok) in [("a_1", true), ("r#type", true), ("1a", false), ("a b", false), ("", false)] {
            assert_eq!(is_name(n), ok, "{n}");
        }
    }
}
