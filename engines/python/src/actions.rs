//! Quick fixes and refactorings.

use crate::{annotate, check, create, extract, implement, imports, inline, lint, meant, members, property, relocate, signature, text, turn};
use ruff_db::files::File;
use ruff_text_size::Ranged as _;
use serde_json::{Value, json};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_server::extension::Context;

/// `textDocument/codeAction`.
pub fn offered(db: &ProjectDatabase, file: File, params: &Value) -> Value {
    let only: Option<Vec<&str>> = params["context"]["only"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect());
    let wants = |kind: &str| only.as_ref().is_none_or(|o| o.iter().any(|k| kind == *k || kind.starts_with(&format!("{k}."))));
    let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
    let mut out = Vec::new();
    if wants("quickfix") {
        for d in params["context"]["diagnostics"].as_array().into_iter().flatten() {
            quick_fixes(db, file, uri, d, &mut out);
        }
    }
    if wants("quickfix") {
        let range = text::offsets(db, file, &params["range"]);
        let offers = salsa::attach(db, || create::offers(db, file, range));
        out.extend(offers.into_iter().map(|o| o.action(uri, &params["range"])));
    }
    if only.is_none() || only.as_ref().is_some_and(|o| o.iter().any(|k| k.starts_with("refactor"))) {
        let range = text::offsets(db, file, &params["range"]);
        let offers = salsa::attach(db, || {
            // Code of two cells can't become one.
            if text::is_across_cells(db, file, range) {
                return vec![];
            }
            let mut all = extract::offers(db, file, range);
            all.extend(inline::offers(db, file, range));
            all.extend(signature::offer(db, file, range));
            all.extend(members::offers(db, file, range));
            all.extend(relocate::offer(db, file, range));
            all.extend(turn::offers(db, file, range));
            all.extend(property::offers(db, file, range));
            all.extend(implement::offers(db, file, range));
            all.extend(annotate::offers(db, file, range));
            all
        });
        out.extend(offers.into_iter().map(|o| o.action(uri, &params["range"])));
        for d in lint::rewrites(db, file, range).iter().filter_map(|d| check::of_ruff(db, file, d)["data"].get("fix").cloned()).take(12) {
            let title = d["title"].as_str().unwrap_or("Rewrite");
            let title = if d["safe"] == true { title.to_string() } else { format!("{title} (may change what the code does)") };
            out.push(json!({"title": title, "kind": "refactor.rewrite.ruff", "edit": edit(uri, d["edits"].clone())}));
        }
    }
    if only.is_none() {
        // Last, because the problem stays.
        for d in params["context"]["diagnostics"].as_array().into_iter().flatten() {
            ignores(db, file, uri, d, &mut out);
        }
    }
    // Asked for by name only: the core has a command for it.
    if only.is_some()
        && wants("source.organizeImports")
        && let Some(now) = lint::organize_imports(db, file)
    {
        out.push(json!({"title": "Organize imports", "kind": "source.organizeImports", "edit": edit(uri, now)}));
    }
    json!(out)
}

/// A refactoring that can be had here.
pub struct Offer {
    pub what: &'static str,
    pub title: String,
    pub kind: &'static str,
    /// What the agent may choose: a name, a path, a signature.
    pub new_name: Option<String>,
    /// Why it can't be had after all.
    pub refused: Option<String>,
}

impl Offer {
    fn action(self, uri: &str, range: &Value) -> Value {
        let mut data = json!({"what": self.what, "uri": uri, "range": range});
        if let Some(n) = self.new_name {
            data["newName"] = json!(n);
        }
        match self.refused {
            Some(why) => json!({"title": self.title, "kind": self.kind, "disabled": {"reason": why}}),
            None => json!({"title": self.title, "kind": self.kind, "data": data}),
        }
    }
}

/// `codeAction/resolve`: does what an offer promised.
pub fn resolved(context: &Context, mut action: Value) -> Result<Value, String> {
    if action.get("edit").is_some() {
        return Ok(action);
    }
    let data = action["data"].clone();
    let uri = data["uri"].as_str().unwrap_or("");
    let (db, file) = text::find(context.projects, uri).ok_or_else(|| format!("{uri} can't be read"))?;
    let range = text::offsets(db, file, &data["range"]);
    let name = data["newName"].as_str().unwrap_or("").trim();
    let (change, note) = salsa::attach(db, || match data["what"].as_str() {
        Some(relocate::WHAT) => Ok((relocate::done(db, file, range, name)?, None)),
        Some(signature::WHAT) => signature::done(db, file, range, name),
        Some(what @ (extract::FUNCTION | extract::VARIABLE | extract::EVERYWHERE | extract::CONSTANT | extract::PARAMETER)) => {
            Ok((extract::done(db, file, range, what, name)?, None))
        }
        Some(what @ (inline::VARIABLE | inline::FUNCTION)) => Ok((inline::done(db, file, range, what)?, None)),
        Some(what @ (members::UP | members::DOWN | members::SUPERCLASS | members::PROTOCOL | members::DELETE)) => Ok((members::done(db, file, range, what, name)?, None)),
        Some(what @ (turn::FUNCTION | turn::METHOD | turn::INVERT | turn::DATACLASS | turn::OBJECT | turn::ALIAS)) => turn::done(db, file, range, what, name),
        Some(what @ (implement::IMPLEMENT | implement::OVERRIDE)) => implement::done(db, file, range, what, name),
        Some(annotate::WHAT) => annotate::done(db, file, range),
        Some(what @ (property::PROPERTY | property::METHOD | property::HIDE)) => property::done(db, file, range, what, name),
        Some(what) if create::ALL.contains(&what) => create::done(db, file, range, what, name),
        _ => Err("this is not offered here any more".to_string()),
    })?;
    if let Some(note) = note {
        context.notify("semadex/note", json!({"message": note}));
    }
    action["edit"] = change.into_edit(db);
    Ok(action)
}

pub fn edit(uri: &str, edits: Value) -> Value {
    json!({"changes": {uri: edits}})
}

fn quick_fixes(db: &ProjectDatabase, file: File, uri: &str, d: &Value, out: &mut Vec<Value>) {
    let mut offer = |title: &str, edits: Value, preferred: bool| {
        out.push(json!({"title": title, "kind": "quickfix", "diagnostics": [d], "isPreferred": preferred, "edit": edit(uri, edits)}));
    };
    let fix = &d["data"]["fix"];
    if fix.is_object() {
        let title = fix["title"].as_str().unwrap_or("Fix");
        let safe = fix["safe"] == true;
        offer(&if safe { title.to_string() } else { format!("{title} (may change what the code does)") }, fix["edits"].clone(), safe);
    }
    let code = d["code"].as_str().unwrap_or("");
    let range = text::offsets(db, file, &d["range"]);
    let meant = &d["data"]["meant"];
    if let Some(title) = meant["title"].as_str() {
        offer(title, meant["edits"].clone(), false);
    }
    if d["source"] == check::TY {
        if code == "unresolved-reference"
            && let Some(fixes) = salsa::attach(db, || meant::early(db, file, range))
        {
            for (n, f) in fixes.iter().enumerate() {
                offer(f["title"].as_str().unwrap_or(""), f["edits"].clone(), n == 0);
            }
            return;
        }
        let mut found = salsa::attach(db, || ty_ide::code_actions(db, db.program_file(file), range, code));
        // Words that aren't Python yet are no names to import.
        if meant::is_in_broken_line(&imports::Source::new(db, file), range) {
            found.clear();
        }
        // Not what a type checker brings along for itself.
        found.retain(|a| !a.title.starts_with("import mypy.typeshed."));
        let away = |a: &ty_ide::QuickFix| a.title.strip_prefix("import ").map_or(0, |name| salsa::attach(db, || meant::distance_of(db, file, name)));
        let mut found: Vec<_> = found.into_iter().filter(|a| !is_ignore(&a.title)).map(|a| (!a.preferred, away(&a), a)).collect();
        found.sort_by_key(|(is_last, away, _)| (*is_last, *away));
        // Packages that happen to be installed, too, have a name such as `Path`.
        let mut far = 0;
        found.retain(|(_, away, _)| {
            far += u32::from(*away >= 3);
            *away < 3 || far <= 4
        });
        for (_, _, a) in found.into_iter().take(12) {
            // ty puts it above all others, also right below the docstring.
            let source = imports::Source::new(db, file);
            let below = |e: ruff_diagnostics::Edit| {
                let line = e.content().unwrap_or("").strip_suffix('\n').filter(|t| e.range().is_empty() && (t.starts_with("import ") || t.starts_with("from ")) && !t.contains('\n'));
                line.map(|l| imports::add_imports(&source, &[l.to_string()])).map_or(e.clone(), |(at, text)| ruff_diagnostics::Edit::range_replacement(text, at))
            };
            let edits: Vec<_> = a.edits.into_iter().map(below).collect();
            offer(&a.title, text::edits(db, file, &edits), a.preferred);
        }
    }
}

fn is_ignore(title: &str) -> bool {
    title.starts_with("Ignore '")
}

/// A comment that keeps a problem from being reported again.
fn ignores(db: &ProjectDatabase, file: File, uri: &str, d: &Value, out: &mut Vec<Value>) {
    let code = d["code"].as_str().unwrap_or("");
    let mut offer = |title: &str, edits: Value| out.push(json!({"title": title, "kind": "source.ignore", "edit": edit(uri, edits)}));
    if d["source"] == check::TY {
        let range = text::offsets(db, file, &d["range"]);
        let found = salsa::attach(db, || ty_ide::code_actions(db, db.program_file(file), range, code));
        for a in found.iter().filter(|a| is_ignore(&a.title)) {
            offer(&a.title, text::edits(db, file, &a.edits));
        }
    } else if d["source"] == check::RUFF {
        let line = d["range"]["end"]["line"].clone();
        offer(&format!("Ignore '{code}' for this line"), text::append_to_line(db, file, &line, &format!("  # noqa: {code}")));
    }
}
