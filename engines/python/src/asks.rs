//! Members, documentation and implementations: ty's answers, laid out for a reader without an editor.

use crate::imports::Source;
use crate::text;
use ruff_db::files::File;
use ruff_text_size::{Ranged, TextRange, TextSize};
use serde_json::{Value, json};
use ty_ide::{CompletionCapabilities, CompletionKind as Kind, CompletionSettings, MarkupKind, NavigationTarget};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::ProgramEnvironment;

/// `textDocument/completion`, without what every object has, unless `__` is typed.
pub fn members(db: &ProjectDatabase, file: File, at: TextSize) -> Value {
    let program = db.program_file(file);
    let source = ruff_db::source::source_text(db, file);
    let before = &source.as_str()[..at.to_usize()];
    let typed = before.rsplit(|c: char| c != '_' && !c.is_alphanumeric()).next().unwrap_or("");
    let after_dot = before[..before.len() - typed.len()].ends_with('.');
    let settings = CompletionSettings { auto_import: true, complete_function_parentheses: false };
    let env = ProgramEnvironment::from_file(program);
    let found = salsa::attach(db, || ty_ide::completion(db, &settings, CompletionCapabilities::default(), program, at));
    let is_shown = |name: &str| !name.starts_with("__") || typed.starts_with("__");
    let items = found.into_iter().filter(|c| is_shown(&c.name)).enumerate().map(|(i, c)| {
        let detail = salsa::attach(db, || c.ty.map(|ty| ty.display(db, &env).to_string()));
        let mut item = json!({"label": c.name, "kind": number(c.kind, after_dot), "sortText": format!("{i:06}")});
        if let Some(d) = detail {
            item["detail"] = json!(short(&d));
        }
        if let (Some(module), Some(edit)) = (c.module_name, &c.import) {
            item["detail"] = json!(format!("import from {module}"));
            item["additionalTextEdits"] = text::edits(db, file, std::slice::from_ref(edit));
        }
        item
    });
    json!({"isIncomplete": false, "items": items.collect::<Vec<_>>()})
}

/// `(item: Item) -> None` from `bound method Cart.add(item: Item) -> None`.
fn short(ty: &str) -> &str {
    if ty.starts_with("def ") || ty.starts_with("bound method ") {
        let name = ty.find('(').unwrap_or(0);
        let generic = ty.find('[').filter(|g| *g < name);
        return &ty[generic.unwrap_or(name)..];
    }
    ty
}

fn number(kind: Option<Kind>, after_dot: bool) -> u8 {
    match kind {
        Some(Kind::Method) => 2,
        Some(Kind::Function) => 3,
        Some(Kind::Constructor) => 4,
        Some(Kind::Class) => 7,
        Some(Kind::Interface) => 8,
        Some(Kind::Module) => 9,
        Some(Kind::Property) => 10,
        Some(Kind::Enum) => 13,
        Some(Kind::Keyword) => 14,
        Some(Kind::EnumMember) => 20,
        Some(Kind::Constant) => 21,
        Some(Kind::TypeParameter) => 25,
        _ if after_dot => 5,
        _ => 6,
    }
}

/// `textDocument/hover`.
pub fn about(db: &ProjectDatabase, file: File, at: TextSize) -> Value {
    let Some(found) = salsa::attach(db, || ty_ide::hover(db, db.program_file(file), at)) else { return Value::Null };
    let shown = salsa::attach(db, || found.display(db, MarkupKind::Markdown).to_string());
    json!({"contents": {"kind": "markdown", "value": plain(&shown)}})
}

/// Takes back the backslashes that ty puts before what Markdown would read as marks, and makes
/// fences as short as they can be.
fn plain(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut lines = markdown.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let fence = line.trim_start();
        let ticks = fence.len() - fence.trim_start_matches('`').len();
        if ticks >= 3 {
            let end = &fence[..ticks];
            let code: Vec<&str> = lines.by_ref().take_while(|l| l.trim() != end).collect();
            let code = code.concat();
            let short = if code.contains("```") { end } else { "```" };
            let code = without_scopes(&code);
            let code = code.trim_end();
            let newline = if code.is_empty() { "" } else { "\n" };
            out.push_str(&format!("{short}{}{code}{newline}{short}\n", &fence[ticks..]));
            continue;
        }
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\\' || !chars.peek().is_some_and(char::is_ascii_punctuation) {
                out.push(c);
            } else {
                out.extend(chars.next());
            }
        }
    }
    out
}

/// ty writes `T'return` for a type variable that belongs to a function which is returned.
fn without_scopes(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(at) = rest.find("'return") {
        let is_scope = rest[..at].ends_with(|c: char| c == '_' || c.is_alphanumeric()) && !rest[at + 7..].starts_with(|c: char| c == '\'' || c == '_' || c.is_alphanumeric());
        out.push_str(&rest[..if is_scope { at } else { at + 7 }]);
        rest = &rest[at + 7..];
    }
    out + rest
}

/// `textDocument/implementation`, without the class or method that was asked about.
pub fn implementations(db: &ProjectDatabase, file: File, at: TextSize) -> Value {
    let program = db.program_file(file);
    let key = |t: &NavigationTarget| (t.file(), t.focus_range());
    let own: Vec<_> = salsa::attach(db, || ty_ide::goto_definition(db, program, at)).into_iter().flat_map(|r| r.value).map(|t| key(&t)).collect();
    let of = |program, at| salsa::attach(db, || ty_ide::goto_implementation(db, program, at)).map(|r| r.value);
    // ty doesn't answer in an import, so ask where the name is from.
    let found = of(program, at).or_else(|| own.first().and_then(|(file, name)| of(db.program_file(*file), name.start())));
    let places = found.into_iter().flatten().filter(|t| !own.contains(&key(t))).filter_map(|t| {
        let path = text::disk_path(db, t.file())?;
        Some(json!({"uri": text::uri_of(path), "range": text::range(db, t.file(), t.focus_range())}))
    });
    json!(places.collect::<Vec<_>>())
}

/// `typeHierarchy/supertypes`, without `object`, and with the code of the standard library in place
/// of its stubs.
pub fn supertypes(db: &ProjectDatabase, file: File, at: TextSize) -> Value {
    let file = text::vendored(db, file);
    let found = salsa::attach(db, || ty_ide::type_hierarchy_supertypes(db, db.program_file(file), at));
    let items = found.into_iter().filter(|t| t.name.as_str() != "object").filter_map(|t| {
        let real = salsa::attach(db, || ty_ide::goto_definition(db, db.program_file(t.file), t.selection_range.start()));
        let real = real.into_iter().flat_map(|r| r.value).find(|r| text::disk_path(db, r.file()).is_some_and(|p| p.extension() == Some("py")));
        let (file, full, name) = real.map_or((t.file, t.full_range, t.selection_range), |r| (r.file(), r.full_range(), r.focus_range()));
        let path = match file.path(db) {
            ruff_db::files::FilePath::Vendored(p) => ty_ide::cached_vendored_path(db, p)?,
            _ => text::disk_path(db, file)?.to_path_buf(),
        };
        Some(json!({"name": t.name, "kind": 5, "detail": t.detail, "uri": text::uri_of(&path),
            "range": text::range(db, file, full), "selectionRange": text::range(db, file, name)}))
    });
    json!(items.collect::<Vec<_>>())
}

/// `typeHierarchy/subtypes`. ty reads all packages for it, and they have no class from here: seconds in a large project.
pub fn subtypes(db: &ProjectDatabase, file: File, at: TextSize) -> Value {
    let file = text::vendored(db, file);
    let found: Vec<(String, File, TextRange, TextRange)> = if crate::members::is_ours(db, file) {
        let s = Source::new(db, file);
        let Some(class) = crate::members::class_at(&s, TextRange::empty(at)) else { return json!([]) };
        let below = crate::members::below(db, &crate::signature::Place { file, name: class.name.range() });
        below.into_iter().filter_map(|(name, p)| Some((name, p.file, crate::members::class_at(&Source::new(db, p.file), p.name)?.range(), p.name))).collect()
    } else {
        let all = salsa::attach(db, || ty_ide::type_hierarchy_subtypes(db, db.program_file(file), at));
        all.into_iter().map(|t| (t.name.to_string(), t.file, t.full_range, t.selection_range)).collect()
    };
    let items = found.into_iter().filter_map(|(name, file, full, at)| {
        let path = match file.path(db) {
            ruff_db::files::FilePath::Vendored(p) => ty_ide::cached_vendored_path(db, p)?,
            _ => text::disk_path(db, file)?.to_path_buf(),
        };
        let module = crate::members::module(db, &Source::new(db, file)).0;
        Some(json!({"name": name, "kind": 5, "detail": module, "uri": text::uri_of(&path), "range": text::range(db, file, full), "selectionRange": text::range(db, file, at)}))
    });
    json!(items.collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn shows_text_as_it_was_written() {
        assert_eq!(plain("a\\_b\n\n```````python\n    x = 1\n\n```````\nend"), "a_b\n\n```python\n    x = 1\n```\nend");
        assert_eq!(plain("````md\n```\ncode\n```\n````\n"), "````md\n```\ncode\n```\n````\n");
        assert_eq!(plain("```python\nf(x: T_f'return, y: Literal['return'])\n```\n"), "```python\nf(x: T_f, y: Literal['return'])\n```\n");
    }
}
