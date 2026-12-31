//! Errors that need no types and no other file.

use crate::text;
use serde_json::{Value, json};
use std::path::Path;
use tsrs_ast::SourceFileParseOptions;
use tsrs_core::ScriptKind;
use tsrs_core::arena::Region;

pub fn errors(file: &Path, source: &str) -> Vec<Value> {
    let translated = (!crate::flow::is_translated(source)).then(|| crate::flow::for_syntax(file, source)).flatten();
    let (parse_text, kind) = match &translated {
        Some((ts, _)) => (ts.as_str(), ScriptKind::TSX),
        None if crate::flow::is_translated(source) => (source, ScriptKind::TSX),
        None => (
            source,
            match file.extension().and_then(|e| e.to_str()) {
                Some("tsx") => ScriptKind::TSX,
                Some("jsx" | "js" | "mjs" | "cjs") => ScriptKind::JSX,
                _ => ScriptKind::TS,
            },
        ),
    };
    // Everything the parser allocates is freed with the region.
    let region = Region::new(64 << 10);
    let _scope = region.enter();
    let raw = crate::platform::slash(file);
    let file_name = if raw.starts_with('/') || crate::platform::has_drive_prefix(&raw) { raw } else { format!("/{raw}") };
    let options = SourceFileParseOptions { file_name, ..Default::default() };
    let parsed = tsrs_parser::parse_source_file_owned(options, parse_text.to_owned(), kind);
    let mut found: Vec<Value> = parsed
        .diagnostics()
        .iter()
        .map(|d| {
            let (start, end) = (d.pos().unwrap_or(0) as usize, d.end().unwrap_or(0) as usize);
            json!({"range": text::range(parse_text, start, end), "severity": 1, "code": d.code(), "source": "ts", "message": d.localize()})
        })
        .collect();
    if let Some((ts, map)) = &translated {
        for d in &mut found {
            crate::flow::map_syntax_diag(source, ts, map, d);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_what_cannot_be_read_is_an_error() {
        let codes = |s: &str| super::errors("/a.ts".as_ref(), s).iter().map(|d| d["code"].as_i64().unwrap()).collect::<Vec<_>>();
        assert!(codes("const a: string = 1; b.c; @d class E {}").is_empty());
        assert_eq!(codes("const a = ;"), [1109]);
    }
}
