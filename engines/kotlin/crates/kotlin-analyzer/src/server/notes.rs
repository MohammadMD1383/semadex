//! semadex: what an answer can't say of itself, told before it with
//! `semadex/note`: where a member may be used too.

use ide::Cancellable;
use lsp_server::{Message, Notification};
use serde_json::json;
use vfs::{FileId, LineIndex};

use super::handlers::Snapshot;

const METHOD: &str = "semadex/note";
const MOST_PLACES: usize = 8;

/// Names the places that were `left` out of an answer about the member at
/// `offset` because the type before its name isn't known there.
pub(super) fn unsure(
    snapshot: &Snapshot,
    file: FileId,
    offset: usize,
    left: &str,
) -> Cancellable<()> {
    let uses = snapshot.analysis.unsure_uses(file, offset)?;
    let Some(first) = uses.first() else {
        return Ok(());
    };
    let mut places = Vec::new();
    for unsure in uses.iter().take(MOST_PLACES) {
        let text = snapshot.analysis.file_text(unsure.file)?;
        let (Some(text), Some(path)) = (text, snapshot.paths.get(unsure.file.index())) else {
            continue;
        };
        let start = unsure.range.start as usize;
        let line = LineIndex::new(&text).line_column(&text, start).line + 1;
        let shown = path.strip_prefix(&snapshot.root).unwrap_or(path);
        places.push(format!("{}:{line}", shown.display()));
    }
    let text = snapshot.analysis.file_text(first.file)?.unwrap_or_default();
    let name = text.get(first.range.start as usize..first.range.end as usize);
    let more = match uses.len().saturating_sub(MOST_PLACES) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let message = format!(
        "{left}, because the type before `.{}` is unknown there: {}{more}",
        name.unwrap_or_default(),
        places.join(", ")
    );
    let note = Notification::new(METHOD.to_owned(), json!({ "message": message }));
    let _ = snapshot.sender.send(Message::Notification(note));
    Ok(())
}
