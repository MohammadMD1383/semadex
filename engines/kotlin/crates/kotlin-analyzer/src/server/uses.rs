//! semadex: `semadex/uses`: all that the code of some files uses of the
//! workspace, and what their members override. The core makes a graph of the
//! whole project of it.
//!
//! ```json
//! {
//!   "targets": ["file:///p/A.kt"],
//!   "files": [{
//!     "uses": [[line, character, target, line there, character there]],
//!     "overrides": [[line, character, [target, line there, character there]]]
//!   }]
//! }
//! ```
//!
//! `files` has one entry for each file asked about, in that order. What
//! overrides something of a library has `null` for it.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;

use ide::{Cancellable, Declared, FileUses};
use rayon::prelude::*;
use serde_json::{Value, json};
use vfs::{FileId, LineIndex};

use super::convert;
use super::handlers::Snapshot;

pub(super) const METHOD: &str = "semadex/uses";

#[derive(serde::Deserialize)]
pub(super) struct Params {
    uris: Vec<lsp_types::Uri>,
}

/// A file with a number, to write places in it.
struct Place {
    number: usize,
    text: Arc<str>,
    index: LineIndex,
}

#[derive(Default)]
struct Places {
    targets: Vec<String>,
    known: HashMap<FileId, Option<Place>>,
}

impl Places {
    fn at(&mut self, snapshot: &Snapshot, (file, range): Declared) -> Cancellable<Option<Value>> {
        let place = match self.known.entry(file) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let text = snapshot.analysis.file_text(file)?;
                let place = snapshot.uri_of_file(file).zip(text).map(|(uri, text)| {
                    self.targets.push(uri.as_str().to_owned());
                    Place {
                        number: self.targets.len() - 1,
                        index: LineIndex::with_unit(&text, snapshot.encoding),
                        text,
                    }
                });
                new.insert(place)
            }
        };
        Ok(place.as_ref().map(|place| {
            let start = convert::position(&place.index, &place.text, range.start as usize);
            json!([place.number, start.line, start.character])
        }))
    }
}

pub(super) fn handle(snapshot: &Snapshot, params: Params) -> Cancellable<Value> {
    let known: HashMap<&Path, FileId> = snapshot
        .analysis
        .workspace_files()?
        .into_iter()
        .filter_map(|file| Some((snapshot.paths.get(file.index())?.as_path(), file)))
        .collect();
    let files: Vec<Option<FileId>> = params
        .uris
        .iter()
        .map(|uri| known.get(convert::path_of(uri)?.as_path()).copied())
        .collect();
    let chunk = files
        .len()
        .div_ceil(rayon::current_num_threads().max(1) * 4)
        .max(1);
    let parts: Vec<(Snapshot, &[Option<FileId>])> = files
        .chunks(chunk)
        .map(|files| (snapshot.with_analysis_clone(), files))
        .collect();
    let found: Vec<Cancellable<Vec<FileUses>>> = parts
        .into_par_iter()
        .map(|(snapshot, files)| {
            let uses = |file: &Option<FileId>| match file {
                Some(file) => snapshot.analysis.file_uses(*file),
                None => Ok(FileUses::default()),
            };
            files.iter().map(uses).collect()
        })
        .collect();
    let found = found.into_iter().collect::<Cancellable<Vec<_>>>()?;
    let mut places = Places::default();
    let mut answers = Vec::with_capacity(files.len());
    for (file, found) in files.iter().zip(found.into_iter().flatten()) {
        let mut answer = json!({ "uses": [], "overrides": [] });
        let text = match file {
            Some(file) => snapshot.analysis.file_text(*file)?,
            None => None,
        };
        if let Some(text) = text {
            let index = LineIndex::with_unit(&text, snapshot.encoding);
            let own = |range: syntax::TextRange| {
                let start = convert::position(&index, &text, range.start as usize);
                (start.line, start.character)
            };
            let mut uses = Vec::with_capacity(found.uses.len());
            for (range, target) in found.uses {
                let (line, character) = own(range);
                if let Some(target) = places.at(snapshot, target)? {
                    uses.push(json!([line, character, target[0], target[1], target[2]]));
                }
            }
            let mut overrides = Vec::with_capacity(found.overrides.len());
            for (range, target) in found.overrides {
                let (line, character) = own(range);
                let target = match target {
                    Some(target) => places.at(snapshot, target)?,
                    None => None,
                };
                overrides.push(json!([line, character, target]));
            }
            answer = json!({ "uses": uses, "overrides": overrides });
        }
        answers.push(answer);
    }
    Ok(json!({ "targets": places.targets, "files": answers }))
}
