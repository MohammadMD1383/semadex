//! semadex: `semadex/shape`: code of a shape in some files, or what the
//! files would be with another shape there.
//!
//! ```json
//! {
//!   "files": [{
//!     "uri": "file:///p/A.kt",
//!     "places": [{ "range": {}, "meanings": [["listOf", "kotlin.collections.listOf"]], "new": "" }],
//!     "left": [[{}, "why it stays"]],
//!     "edits": [],
//!     "unknown": ["Missing"]
//!   }]
//! }
//! ```
//!
//! Only files with such code are told of. `error` says what is wrong with
//! the pattern or its replacement; nothing was looked for then.

use std::collections::HashMap;
use std::path::Path;

use ide::{Cancellable, Shape, ShapeChange};
use rayon::prelude::*;
use serde_json::{Value, json};
use syntax::TextRange;
use vfs::{FileId, LineIndex};

use super::convert;
use super::handlers::Snapshot;

pub(super) const METHOD: &str = "semadex/shape";

#[derive(serde::Deserialize)]
pub(super) struct Params {
    uris: Vec<lsp_types::Uri>,
    pattern: String,
    /// What replaces the code; without it, the code is only found.
    #[serde(default)]
    new: Option<String>,
    /// Placeholders and the types they have to have.
    #[serde(default)]
    types: Vec<(String, String)>,
    /// What names of the pattern have to mean.
    #[serde(default)]
    meanings: Vec<(String, String)>,
}

/// What a file has: the answer for it, or what is wrong with the question.
type Told = Result<Option<Value>, String>;

pub(super) fn handle(snapshot: &Snapshot, params: Params) -> Cancellable<Value> {
    let wrong = |error: String| Ok(json!({ "error": error, "files": [] }));
    let is_change = params.new.is_some();
    let new = params.new.as_deref();
    let shape = match Shape::read(&params.pattern, new, params.types, params.meanings) {
        Ok(shape) => shape,
        Err(error) => return wrong(error),
    };
    let of_workspace: HashMap<&Path, FileId> = snapshot
        .analysis
        .workspace_files()?
        .into_iter()
        .filter_map(|file| Some((snapshot.paths.get(file.index())?.as_path(), file)))
        .collect();
    let files: Vec<FileId> = params
        .uris
        .iter()
        .filter_map(|uri| of_workspace.get(convert::path_of(uri)?.as_path()).copied())
        .collect();
    let chunk = files
        .len()
        .div_ceil(rayon::current_num_threads().max(1) * 4)
        .max(1);
    let parts: Vec<(Snapshot, &[FileId])> = files
        .chunks(chunk)
        .map(|files| (snapshot.with_analysis_clone(), files))
        .collect();
    let told: Vec<Cancellable<Vec<Told>>> = parts
        .into_par_iter()
        .map(|(snapshot, files)| {
            let of_file = |file: &FileId| told_of(&snapshot, *file, &shape, is_change);
            files.iter().map(of_file).collect()
        })
        .collect();
    let mut answers = Vec::new();
    for told in told
        .into_iter()
        .collect::<Cancellable<Vec<_>>>()?
        .into_iter()
        .flatten()
    {
        match told {
            Ok(answer) => answers.extend(answer),
            Err(error) => return wrong(error),
        }
    }
    Ok(json!({ "files": answers }))
}

fn told_of(snapshot: &Snapshot, file: FileId, shape: &Shape, is_change: bool) -> Cancellable<Told> {
    let (places, change) = match is_change {
        false => (
            snapshot.analysis.shape_hits(file, shape)?,
            ShapeChange::default(),
        ),
        true => match snapshot.analysis.shape_change(file, shape)? {
            Ok(change) => (Vec::new(), change),
            Err(error) => return Ok(Err(error)),
        },
    };
    if places.is_empty() && change.places.is_empty() && change.left.is_empty() {
        return Ok(Ok(None));
    }
    let text = snapshot.analysis.file_text(file)?;
    let Some((uri, text)) = snapshot.uri_of_file(file).zip(text) else {
        return Ok(Ok(None));
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let range = |range: TextRange| convert::range(&index, &text, range);
    let found = places
        .iter()
        .map(|hit| json!({ "range": range(hit.range), "meanings": hit.meanings }));
    let changed = change
        .places
        .iter()
        .map(|(place, new)| json!({ "range": range(*place), "new": new }));
    let left = change
        .left
        .iter()
        .map(|(place, why)| json!([range(*place), why]));
    let edits = change
        .edits
        .iter()
        .map(|edit| json!({ "range": range(edit.range), "newText": edit.new_text }));
    Ok(Ok(Some(json!({
        "uri": uri.as_str(),
        "places": found.chain(changed).collect::<Vec<_>>(),
        "left": left.collect::<Vec<_>>(),
        "edits": edits.collect::<Vec<_>>(),
        "unknown": change.unknown,
    }))))
}
