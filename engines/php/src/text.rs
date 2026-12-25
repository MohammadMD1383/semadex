//! LSP positions (line and UTF-16 column) to byte offsets and back.

/// The byte offset of a position, cut to the end of its line.
pub fn offset(text: &str, line: u32, character: u32) -> usize {
    let start = match line {
        0 => 0,
        n => text.match_indices('\n').nth(n as usize - 1).map_or(text.len(), |(i, _)| i + 1),
    };
    let mut units = 0;
    for (i, c) in text[start..].char_indices() {
        if units >= character || c == '\n' {
            return start + i;
        }
        units += c.len_utf16() as u32;
    }
    text.len()
}

/// The words of a finding.
pub fn message(d: &tower_lsp_server::gen_lsp_types::Diagnostic) -> &str {
    use tower_lsp_server::gen_lsp_types::Message;
    match &d.message {
        Message::String(s) => s,
        Message::MarkupContent(m) => &m.value,
    }
}

/// Line starts, for many conversions in one file.
pub struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Self {
        let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        Self { text, starts }
    }

    pub fn position(&self, offset: usize) -> tower_lsp_server::gen_lsp_types::Position {
        let mut offset = offset.min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line = self.starts.partition_point(|&s| s <= offset) - 1;
        let character = self.text[self.starts[line]..offset].encode_utf16().count();
        tower_lsp_server::gen_lsp_types::Position { line: line as u32, character: character as u32 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_utf16() {
        let t = "a\n'😀' x\nz";
        let at = t.find('x').unwrap();
        let p = Lines::new(t).position(at);
        assert_eq!((p.line, p.character), (1, 5));
        assert_eq!(offset(t, 1, 5), at);
        assert_eq!(offset(t, 0, 99), 1);
        assert_eq!(offset(t, 9, 0), t.len());
    }
}
