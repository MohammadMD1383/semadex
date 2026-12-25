//! Hover on a declaration. PHPantom answers only where a name is used.

use phpantom_lsp::Backend;
use tower_lsp_server::LanguageServer;
use tower_lsp_server::gen_lsp_types::*;

use crate::text::{Lines, offset};

/// The signature and doc comment of the symbol declared at this position.
pub async fn declaration(b: &Backend, uri: &Uri, at: Position) -> Option<Hover> {
    let text = b.open_files().read().get(uri.as_str())?.clone();
    let params = DocumentSymbolParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let DocumentSymbolResponse::DocumentSymbolList(symbols) = b.document_symbol(params).await.ok()?? else { return None };
    let symbol = declared_at(&symbols, at)?;
    let name = offset(&text, symbol.selection_range.start.line, symbol.selection_range.start.character);
    Some(Hover {
        contents: Contents::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value: describe(&text, name) }),
        range: Some(Range { start: symbol.selection_range.start, end: Lines::new(&text).position(name + name_len(&text, name)) }),
    })
}

fn declared_at(symbols: &[DocumentSymbol], at: Position) -> Option<&DocumentSymbol> {
    let within = |r: &Range| (r.start.line, r.start.character) <= (at.line, at.character) && (at.line, at.character) <= (r.end.line, r.end.character);
    symbols.iter().find_map(|s| if within(&s.selection_range) { Some(s) } else { declared_at(s.children.as_deref()?, at) })
}

fn name_len(text: &str, at: usize) -> usize {
    text[at..].find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$').unwrap_or(text.len() - at)
}

/// The declaration around the name at `name`, as Markdown.
fn describe(text: &str, name: usize) -> String {
    let (start, doc) = before(text, name);
    let end = signature_end(text, name);
    let signature = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    let signature = signature.replace("( ", "(").replace(", )", ")").replace(" )", ")");
    let mut out = format!("```php\n{signature}\n```");
    if let Some(doc) = doc {
        out.push_str("\n\n");
        out.push_str(&doc);
    }
    out
}

/// Where the declaration starts, and the doc comment above it.
fn before(text: &str, name: usize) -> (usize, Option<String>) {
    let head = &text[..name];
    // Back to the end of what came before: a statement, a block or a comment.
    let mut start = head.rfind([';', '{', '}']).map_or(0, |i| i + 1);
    // A promoted property or a parameter of a longer list.
    if let Some(i) = open_bracket(&head[start..]) {
        let from = start + i + 1;
        start = from + last_comma(&head[from..]).map_or(0, |c| c + 1);
    }
    let mut doc = None;
    if let Some(e) = head[start..].rfind("*/") {
        let e = start + e;
        if let Some(s) = head[..e].rfind("/*") {
            doc = text[s..e].starts_with("/**").then(|| clean(&text[s + 3..e]));
        }
        start = e + 2;
    }
    // Attributes and line comments between the two.
    let mut rest = head[start..].trim_start();
    loop {
        let skipped = if rest.starts_with("#[") {
            rest.find(']').map(|i| i + 1)
        } else if rest.starts_with("//") || rest.starts_with('#') || rest.starts_with("<?php") {
            rest.find('\n')
        } else {
            None
        };
        match skipped {
            Some(n) => rest = rest[n..].trim_start(),
            None => break,
        }
    }
    (name - rest.len(), doc.filter(|d| !d.is_empty()))
}

fn open_bracket(s: &str) -> Option<usize> {
    let mut depth = 0;
    s.char_indices().rev().find_map(|(i, c)| {
        match c {
            ')' => depth += 1,
            '(' if depth == 0 => return Some(i),
            '(' => depth -= 1,
            _ => {}
        }
        None
    })
}

fn last_comma(s: &str) -> Option<usize> {
    let mut depth = 0;
    s.char_indices().rev().find_map(|(i, c)| {
        match c {
            ')' | ']' => depth += 1,
            '(' | '[' => depth -= 1,
            ',' if depth == 0 => return Some(i),
            _ => {}
        }
        None
    })
}

/// The body, the semicolon, or the end of the parameter list the name is in.
fn signature_end(text: &str, name: usize) -> usize {
    let (mut depth, mut quote) = (0i32, None);
    for (i, c) in text[name..].char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') if depth == 0 => return name + i,
            (None, ')' | ']') => depth -= 1,
            (None, ';' | '{' | ',') if depth == 0 && (c != ',' || !text[name..name + i].contains('(')) => return name + text[name..name + i].trim_end().len(),
            _ => {}
        }
    }
    text.len()
}

/// A doc comment without its stars.
fn clean(doc: &str) -> String {
    let lines: Vec<&str> = doc.lines().map(|l| l.trim().trim_start_matches('*').trim()).collect();
    lines.join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: &str = "<?php\nnamespace A;\n\n/** Things. */\nfinal class C extends B\n{\n    /**\n     * Adds.\n     *\n     * @param int $a first\n     */\n    #[Pure]\n    public function add(\n        int $a,\n        string $b = ',;',\n    ): int {\n        return 1;\n    }\n    const X = 1;\n    public function __construct(private int $p, protected ?C $q = null) {}\n}\n";

    fn at(needle: &str) -> String {
        describe(T, T.find(needle).unwrap())
    }

    #[test]
    fn shows_signature_and_comment() {
        assert_eq!(at("C extends"), "```php\nfinal class C extends B\n```\n\nThings.");
        assert_eq!(at("add("), "```php\npublic function add(int $a, string $b = ',;',): int\n```\n\nAdds.\n\n@param int $a first".replace(",)", ")"));
        assert_eq!(at("X ="), "```php\nconst X = 1\n```");
    }

    #[test]
    fn shows_only_the_promoted_property() {
        assert_eq!(at("$p"), "```php\nprivate int $p\n```");
        assert_eq!(at("$q"), "```php\nprotected ?C $q = null\n```");
    }
}
