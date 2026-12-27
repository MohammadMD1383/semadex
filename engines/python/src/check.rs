//! What `check` says: ty's findings by how certain they are, and Ruff's.
//!
//! An error is what Python fails on when it gets to that line, whatever the values. A type that
//! contradicts an annotation is a warning, because Python runs such code.

use crate::{always, certain, lint, meant, sure, text};
use ruff_db::diagnostic::{Diagnostic, DiagnosticTag, Severity, SubDiagnostic};
use ruff_db::files::{File, FileRange};
use ruff_db::source::source_text;
use ruff_diagnostics::Applicability;
use ruff_text_size::Ranged;
use serde_json::{Value, json};
use ty_project::ProjectDatabase;

pub const TY: &str = "ty";
pub const RUFF: &str = "ruff";
/// What neither of them looks at.
const OWN: &str = "semadex";

/// Everything found in one file, as LSP diagnostics.
pub fn file(db: &ProjectDatabase, file: File) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let known = salsa::attach(db, || db.check_file(file));
    let policy = certain::policy(db, file);
    // A function here says that it returns something else than it does, so what follows from that is not sure.
    let is_misdescribed = known.iter().any(|d| matches!(d.id().as_str(), "invalid-explicit-return" | "invalid-generator-return-type"));
    for d in &known {
        let Some(mut level) = certain::level(db, &policy, file, d) else { continue };
        if is_misdescribed && level == Severity::Error && d.id().as_str() == "missing-attribute" && !salsa::attach(db, || certain::is_on_exact_object(db, file, d)) {
            level = Severity::Warning;
        }
        out.push(of_ty(db, file, d, level));
    }
    // A file that can't be read as Python has only that to say.
    if !known.iter().any(Diagnostic::is_invalid_syntax) {
        for d in lint::check(db, file) {
            out.push(of_ruff(db, file, &d));
        }
        for (range, code, message) in salsa::attach(db, || always::fails(db, file)) {
            out.push(json!({"range": text::range(db, file, range), "severity": 1, "code": code, "source": OWN, "message": message}));
        }
    }
    if source_text(db, file).is_notebook() {
        for d in &mut out {
            let at = text::offset(db, file, &d["range"]["start"]);
            if let (Some(n), Some(m)) = (text::cell(db, file, at), d["message"].as_str()) {
                d["message"] = json!(format!("{m} (cell {n})"));
            }
        }
    }
    out.sort_by_key(|d| (d["range"]["start"]["line"].as_u64(), d["range"]["start"]["character"].as_u64()));
    out
}

/// Has ready what `file` needs of this file, for itself and for others.
pub fn prepare(db: &ProjectDatabase, file: File) {
    salsa::attach(db, || db.check_file(file));
    certain::prepare(db, file);
}

fn number(s: Severity) -> u8 {
    match s {
        Severity::Fatal | Severity::Error => 1,
        Severity::Warning => 2,
        Severity::Info => 3,
        Severity::Hint => 4,
    }
}

fn place(db: &ProjectDatabase, r: FileRange) -> Option<Value> {
    let uri = text::uri_of(text::disk_path(db, r.file())?);
    Some(json!({"uri": uri, "range": text::range(db, r.file(), r.range())}))
}

fn of_ty(db: &ProjectDatabase, file: File, d: &Diagnostic, level: Severity) -> Value {
    let mut message = match d.primary_annotation().and_then(|a| a.get_message()) {
        Some(more) => format!("{}: {more}", d.headline_message()),
        None => d.headline_message().to_string(),
    };
    let mut related = Vec::new();
    let mut note = |text: &str, at: Option<FileRange>| {
        if let Some(location) = at.and_then(|at| place(db, at)) {
            related.push(json!({"location": location, "message": text}));
        }
    };
    let at = |a: &ruff_db::diagnostic::Annotation| FileRange::try_from(a.get_span()).ok();
    for a in d.secondary_annotations() {
        note(a.get_message().unwrap_or(""), at(a));
    }
    let is_import = d.id().as_str() == "import-not-found";
    if is_import {
        message += &certain::why_missing(db, file, d.range().unwrap_or_default());
    }
    if d.id().as_str() == "missing-module-member"
        && let Some(package) = certain::hidden_by_a_folder(db, file, d.range().unwrap_or_default())
    {
        message += &format!(": {package} isn't installed, and a folder of the project has its name");
    }
    for s in d.sub_diagnostics().iter().filter(|s| !is_import || s.concise_message().to_str().starts_with("Did you mean")) {
        match s.primary_annotation() {
            Some(a) => note(&s.concise_message().to_str(), at(a)),
            None if is_useful(s) => message += &format!("\n{}", s.concise_message()),
            None => {}
        }
    }
    let meant = if number(level) < 3 && !message.contains("Did you mean") { salsa::attach(db, || meant::by(db, file, d)) } else { None };
    if let Some((_, name)) = &meant {
        message += &format!("\nDid you mean `{name}`?");
    }
    let forgotten = salsa::attach(db, || sure::forgotten_await(db, file, d));
    if let Some((_, with)) = &forgotten {
        message += if with.is_some() { "\nIs `await` missing?" } else { "\nIs `await` missing? It needs an `async def` around it." };
    }
    let range = d.range().map_or_else(|| text::range(db, file, Default::default()), |r| text::range(db, file, r));
    let mut o = json!({"range": range, "severity": number(level), "code": d.id().to_string(), "source": TY, "message": message});
    add_fix(db, file, d, &mut o);
    if let Some((at, name)) = meant {
        o["data"]["meant"] = meant::fix(db, file, at, &name);
    }
    if let Some((at, Some(with))) = forgotten {
        o["data"]["meant"] = json!({"title": "Add `await`", "edits": [{"range": text::range(db, file, at), "newText": with}]});
    }
    if !related.is_empty() {
        o["relatedInformation"] = json!(related);
    }
    tags(d, &mut o);
    o
}

/// Leaves out how ty's rules are configured, which the user of this program can't change here.
fn is_useful(s: &SubDiagnostic) -> bool {
    let text = s.concise_message().to_str().into_owned();
    !["rule `", "make sure your Python environment is properly configured", "Python 3.", "was selected", "Searched in the following paths"].iter().any(|t| text.contains(t))
}

fn tags(d: &Diagnostic, o: &mut Value) {
    let tags: Vec<u8> = d.primary_tags().unwrap_or(&[]).iter().map(|t| match t { DiagnosticTag::Unnecessary => 1, DiagnosticTag::Deprecated => 2 }).collect();
    if !tags.is_empty() {
        o["tags"] = json!(tags);
    }
}

pub fn of_ruff(db: &ProjectDatabase, file: File, d: &Diagnostic) -> Value {
    let range = d.range().map_or_else(|| text::range(db, file, Default::default()), |r| text::range(db, file, r));
    let fails = d.secondary_code_or_id().to_string();
    // `"a" % x` is right where `x` is a mapping, or a number of NumPy, which looks like one.
    let is_open = d.headline_message().contains("has 0 placeholder");
    let fails = !is_open && sure::FAILS_FOR_RUFF.contains(&fails.as_str()) && d.range().is_some_and(|r| certain::is_to_work(db, file, r));
    let mut o = json!({"range": range, "severity": if fails { 1 } else { 2 }, "code": d.secondary_code_or_id(), "source": RUFF, "message": d.headline_message()});
    add_fix(db, file, d, &mut o);
    tags(d, &mut o);
    o
}

fn add_fix(db: &ProjectDatabase, file: File, d: &Diagnostic, o: &mut Value) {
    if let Some(fix) = d.fix().filter(|f| f.applies(Applicability::Unsafe)) {
        let title = d.first_help_text().map_or_else(|| format!("Fix {}", d.secondary_code_or_id()), str::to_string);
        o["data"] = json!({"fix": {"title": title, "safe": fix.applies(Applicability::Safe), "edits": text::edits(db, file, fix.edits())}});
    }
}
