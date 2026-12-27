//! Flow-to-TypeScript translation with an exact bidirectional offset map.
//!
//! Lexes JavaScript/JSX/Flow accurately (strings, template literals, regexes, comments, JSX
//! elements, and Flow comment types `/*:: ... */` / `/*: ... */`) and emits minimal, non-overlapping
//! edits so unchanged identifiers keep exact 1-to-1 positions for LSP navigation and rename.

use std::ops::Range;

/// Suffix placed after EOF on translated Flow files so `tsrs` parses closed `.js` files as TSX
/// without shifting any byte offset in the file itself.
pub const MARKER: &str = "/*__semadex_flow__*/";

/// Built-in Flow utility and runtime global types, exposed to Flow projects via a virtual `.d.ts`
/// file (or appended on demand for standalone Flow files).
pub const FLOW_LIB_DEFS: &[(&str, &str)] = &[
    ("$ReadOnly", "type $ReadOnly<T> = Readonly<T>;"),
    ("$ReadOnlyArray", "type $ReadOnlyArray<T> = ReadonlyArray<T>;"),
    ("$ReadOnlyMap", "type $ReadOnlyMap<K, V> = ReadonlyMap<K, V>;"),
    ("$ReadOnlySet", "type $ReadOnlySet<T> = ReadonlySet<T>;"),
    ("$Exact", "type $Exact<T> = T;"),
    ("$Shape", "type $Shape<T> = Partial<T>;"),
    ("$Keys", "type $Keys<T> = keyof T;"),
    ("$Values", "type $Values<T> = T[keyof T];"),
    ("$NonMaybeType", "type $NonMaybeType<T> = NonNullable<T>;"),
    ("$PropertyType", "type $PropertyType<T, K extends keyof T> = T[K];"),
    ("$ElementType", "type $ElementType<T, K> = K extends keyof T ? T[K] : any;"),
    ("$Diff", "type $Diff<A, B> = Omit<A, keyof B> & Partial<Pick<A, Extract<keyof A, keyof B>>>;"),
    ("$Rest", "type $Rest<A, B> = Partial<Omit<A, keyof B>>;"),
    ("$KeyMirror", "type $KeyMirror<O> = { [K in keyof O]: K };"),
    ("$ObjMap", "type $ObjMap<T, F = any> = { [K in keyof T]: any };"),
    ("$ObjMapi", "type $ObjMapi<T, F = any> = { [K in keyof T]: any };"),
    ("$ObjMapConst", "type $ObjMapConst<T, V> = { [K in keyof T]: V };"),
    ("$TupleMap", "type $TupleMap<T, F = any> = any;"),
    ("$Call", "type $Call<F, A = any, B = any, C = any, D = any, E = any> = F extends (...args: any[]) => infer R ? R : any;"),
    ("$Subtype", "type $Subtype<T> = T;"),
    ("$Supertype", "type $Supertype<T> = any;"),
    ("$Abstract", "type $Abstract<T> = T;"),
    ("$Exports", "type $Exports<M extends string = string> = any;"),
    ("$CharSet", "type $CharSet<S extends string = string> = string;"),
    ("$FlowFixMe", "type $FlowFixMe = any;"),
    ("$FlowIssue", "type $FlowIssue = any;"),
    ("$FlowExpectedError", "type $FlowExpectedError = any;"),
    ("$FlowIgnore", "type $FlowIgnore = any;"),
    ("$Iterable", "type $Iterable<Yield, Return = any, Next = any> = Iterable<Yield>;"),
    ("$AsyncIterable", "type $AsyncIterable<Yield, Return = any, Next = any> = AsyncIterable<Yield>;"),
    ("$Iterator", "type $Iterator<Yield, Return = any, Next = any> = Iterator<Yield, Return, Next>;"),
    ("$AsyncIterator", "type $AsyncIterator<Yield, Return = any, Next = any> = AsyncIterator<Yield, Return, Next>;"),
    ("Class", "type Class<T> = (new (...args: any[]) => T) & { prototype: T };"),
    ("Exact", "type Exact<T> = T;"),
    ("Keys", "type Keys<T> = keyof T;"),
    ("Values", "type Values<T> = T[keyof T];"),
    ("StringPrefix", "type StringPrefix<P extends string = string> = `${P}${string}`;"),
    ("StringSuffix", "type StringSuffix<S extends string = string> = `${string}${S}`;"),
    ("TimeoutID", "type TimeoutID = ReturnType<typeof setTimeout>;"),
    ("IntervalID", "type IntervalID = ReturnType<typeof setInterval>;"),
    ("AnimationFrameID", "type AnimationFrameID = number;"),
    ("SyntheticEvent", "type SyntheticEvent<T = Element> = any;"),
    ("SyntheticUIEvent", "type SyntheticUIEvent<T = Element> = any;"),
    ("SyntheticMouseEvent", "type SyntheticMouseEvent<T = Element> = any;"),
    ("SyntheticKeyboardEvent", "type SyntheticKeyboardEvent<T = Element> = any;"),
    ("SyntheticFocusEvent", "type SyntheticFocusEvent<T = Element> = any;"),
    ("SyntheticInputEvent", "type SyntheticInputEvent<T = Element> = any;"),
    ("SyntheticClipboardEvent", "type SyntheticClipboardEvent<T = Element> = any;"),
    ("SyntheticCompositionEvent", "type SyntheticCompositionEvent<T = Element> = any;"),
    ("SyntheticDragEvent", "type SyntheticDragEvent<T = Element> = any;"),
    ("SyntheticTouchEvent", "type SyntheticTouchEvent<T = Element> = any;"),
    ("SyntheticWheelEvent", "type SyntheticWheelEvent<T = Element> = any;"),
    ("SyntheticAnimationEvent", "type SyntheticAnimationEvent<T = Element> = any;"),
    ("SyntheticTransitionEvent", "type SyntheticTransitionEvent<T = Element> = any;"),
    ("React$Node", "type React$Node = any;"),
    ("React$Element", "type React$Element<T = any> = any;"),
    ("React$MixedElement", "type React$MixedElement = any;"),
    ("React$ComponentType", "type React$ComponentType<P = any> = any;"),
    ("React$AbstractComponent", "type React$AbstractComponent<C = any, I = any> = any;"),
    ("React$StatelessFunctionalComponent", "type React$StatelessFunctionalComponent<P = any> = any;"),
    ("React$ElementConfig", "type React$ElementConfig<C = any> = any;"),
    ("React$ElementProps", "type React$ElementProps<C = any> = any;"),
    ("React$ElementRef", "type React$ElementRef<C = any> = any;"),
    ("React$Ref", "type React$Ref<T = any> = any;"),
    ("React$RefObject", "type React$RefObject<T = any> = any;"),
    ("React$Context", "type React$Context<T = any> = any;"),
    ("React$ChildrenArray", "type React$ChildrenArray<T = any> = T | ReadonlyArray<T>;"),
    ("React$Key", "type React$Key = string | number;"),
    ("React$Portal", "type React$Portal = any;"),
];

/// Full virtual `.d.ts` file containing all Flow built-in global types.
pub fn flow_lib_dts() -> String {
    let mut out = String::new();
    for (_, def) in FLOW_LIB_DEFS {
        out.push_str("declare ");
        out.push_str(def);
        out.push('\n');
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Virtual TypeScript view for `tsrs` (preserves positions, appends marker and optional prelude).
    Engine { include_prelude: bool },
    /// Permanent conversion to clean idiomatic TypeScript (`rename a.js a.ts` / `run typescript`).
    ToTypeScript,
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub orig_start: usize,
    pub orig_end: usize,
    pub ts_start: usize,
    pub ts_end: usize,
}

/// Exact bidirectional byte-offset map between original Flow source and translated TypeScript.
#[derive(Debug, Clone)]
pub struct SpanMap {
    pub orig_len: usize,
    /// End of translated user code (before any appended Flow prelude/marker).
    pub ts_code_len: usize,
    pub segments: Vec<Segment>,
}

impl SpanMap {
    /// Maps an original Flow byte offset to its translated TypeScript byte offset.
    pub fn orig_to_ts(&self, off: usize) -> usize {
        let idx = self.segments.partition_point(|s| s.orig_end <= off);
        if let Some(seg) = self.segments.get(idx)
            && off >= seg.orig_start
        {
            if off == seg.orig_start {
                return seg.ts_start;
            }
            let rel = off - seg.orig_start;
            return (seg.ts_start + rel).min(seg.ts_end);
        }
        if idx == 0 {
            off.min(self.ts_code_len)
        } else {
            let prev = &self.segments[idx - 1];
            (prev.ts_end + off.saturating_sub(prev.orig_end)).min(self.ts_code_len)
        }
    }

    /// Maps a translated TypeScript byte offset (start of a range) back to original Flow source.
    pub fn ts_to_orig_start(&self, off: usize) -> usize {
        if off >= self.ts_code_len {
            return self.orig_len;
        }
        let idx = self.segments.partition_point(|s| s.ts_end <= off);
        if let Some(seg) = self.segments.get(idx)
            && off >= seg.ts_start
        {
            return seg.orig_start;
        }
        if idx == 0 {
            off.min(self.orig_len)
        } else {
            let prev = &self.segments[idx - 1];
            (prev.orig_end + off.saturating_sub(prev.ts_end)).min(self.orig_len)
        }
    }

    /// Maps a translated TypeScript byte offset (end of a range) back to original Flow source.
    pub fn ts_to_orig_end(&self, off: usize) -> usize {
        if off >= self.ts_code_len {
            return self.orig_len;
        }
        let idx = self.segments.partition_point(|s| s.ts_end < off);
        if let Some(seg) = self.segments.get(idx)
            && off > seg.ts_start
        {
            return seg.orig_end;
        }
        if idx == 0 {
            off.min(self.orig_len)
        } else {
            let prev = &self.segments[idx - 1];
            (prev.orig_end + off.saturating_sub(prev.ts_end)).min(self.orig_len)
        }
    }

    /// Whether a TypeScript offset lies in the synthetic EOF prelude/marker.
    pub fn is_after_code(&self, ts_off: usize) -> bool {
        ts_off >= self.ts_code_len
    }

    /// Whether a TypeScript range overlaps a rewritten synthetic Flow span.
    pub fn overlaps_synthetic(&self, ts_start: usize, ts_end: usize) -> bool {
        if ts_start >= self.ts_code_len {
            return true;
        }
        let idx = self.segments.partition_point(|s| s.ts_end <= ts_start);
        self.segments.get(idx).is_some_and(|s| s.ts_start < ts_end && ts_start < s.ts_end)
    }
}

#[derive(Debug, Clone)]
pub struct Translated {
    pub text: String,
    pub map: SpanMap,
    /// Flow-only utility types still referenced after `ToTypeScript` conversion.
    pub remaining_flow_types: Vec<String>,
}

#[derive(Debug, Clone)]
struct Edit {
    start: usize,
    end: usize,
    text: String,
}

/// Translates Flow source code to TypeScript with a bidirectional `SpanMap`.
pub fn translate(src: &str, mode: Mode) -> Translated {
    let (toks, mut edits) = lex(src);
    let mut rw = Rewriter { src, toks: &toks, edits: Vec::new(), mode, remaining: Vec::new() };
    rw.rewrite_program();
    edits.extend(rw.edits);
    if mode == Mode::ToTypeScript {
        strip_flow_pragma(src, &mut edits);
    }
    let (mut text, segments) = apply_edits(src, edits);
    let ts_code_len = text.len();
    if let Mode::Engine { include_prelude } = mode {
        if include_prelude {
            append_needed_prelude(src, &mut text);
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(MARKER);
    }
    let mut remaining = rw.remaining;
    remaining.sort();
    remaining.dedup();
    Translated {
        text,
        map: SpanMap { orig_len: src.len(), ts_code_len, segments },
        remaining_flow_types: remaining,
    }
}

/// Appends inline local `type` definitions at EOF ONLY for Flow built-in globals actually
/// referenced in `src` (and not declared locally). Never shifts any line/offset in user code.
fn append_needed_prelude(src: &str, out: &mut String) {
    let mut needed = Vec::new();
    for &(name, def) in FLOW_LIB_DEFS {
        if mentions_word(src, name) && !declares_type(src, name) {
            needed.push(def);
        }
    }
    if !needed.is_empty() {
        out.push('\n');
        for def in needed {
            out.push_str(def);
            out.push('\n');
        }
    }
}

fn mentions_word(src: &str, word: &str) -> bool {
    let b = src.as_bytes();
    let mut at = 0;
    while let Some(i) = src[at..].find(word) {
        let s = at + i;
        let e = s + word.len();
        let left_ok = s == 0 || !is_ident_continue(b[s - 1]);
        let right_ok = e == b.len() || !is_ident_continue(b[e]);
        if left_ok && right_ok {
            return true;
        }
        at = s + 1;
    }
    false
}

fn declares_type(src: &str, name: &str) -> bool {
    for kw in ["type ", "interface ", "class ", "enum "] {
        let pat = format!("{kw}{name}");
        if mentions_word(src, &pat) {
            return true;
        }
    }
    false
}

/// Strips `// @flow ...` / `/* @flow ... */` pragma when converting permanently to TypeScript.
fn strip_flow_pragma(src: &str, edits: &mut Vec<Edit>) {
    let bytes = src.as_bytes();
    let mut i = 0;
    if src.starts_with('\u{feff}') {
        i = '\u{feff}'.len_utf8();
    }
    if bytes[i..].starts_with(b"#!") {
        i = src[i..].find('\n').map_or(src.len(), |n| i + n + 1);
    }
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes[i..].starts_with(b"//") {
            let line_end = src[i..].find('\n').map_or(src.len(), |n| i + n);
            let comment = &src[i..line_end];
            if has_pragma_word(comment) {
                let remove_end = if line_end < src.len() { line_end + 1 } else { line_end };
                // Remove leading indentation on that line only if the comment is alone on its line.
                let line_start = src[..i].rfind('\n').map_or(0, |n| n + 1);
                let start = if src[line_start..i].trim().is_empty() { line_start } else { i };
                edits.push(Edit { start, end: remove_end, text: String::new() });
                return;
            }
            i = (line_end + 1).min(src.len());
        } else if bytes[i..].starts_with(b"/*") {
            let Some(rel_end) = src[i + 2..].find("*/") else { return };
            let end = i + 2 + rel_end + 2;
            let comment = &src[i..end];
            if has_pragma_word(comment) {
                // If the block comment contains ONLY the @flow pragma, drop the whole comment line;
                // otherwise drop only the line containing @flow inside a license header.
                let body = comment.trim_start_matches("/*").trim_end_matches("*/");
                let lines: Vec<&str> = body.lines().collect();
                let meaningful: Vec<&str> = lines.iter().map(|l| l.trim().trim_start_matches('*').trim()).filter(|l| !l.is_empty()).collect();
                if meaningful.len() <= 1 {
                    let line_start = src[..i].rfind('\n').map_or(0, |n| n + 1);
                    let start = if src[line_start..i].trim().is_empty() { line_start } else { i };
                    let remove_end = if src[end..].starts_with('\n') { end + 1 } else if src[end..].starts_with("\r\n") { end + 2 } else { end };
                    edits.push(Edit { start, end: remove_end, text: String::new() });
                } else {
                    let mut cur = i;
                    for raw_line in comment.split_inclusive('\n') {
                        if has_pragma_word(raw_line) {
                            edits.push(Edit { start: cur, end: cur + raw_line.len(), text: String::new() });
                            break;
                        }
                        cur += raw_line.len();
                    }
                }
                return;
            }
            i = end;
        } else {
            return;
        }
    }
}

fn has_pragma_word(comment: &str) -> bool {
    for tag in ["@flow", "@noflow"] {
        for rest in comment.split(tag).skip(1) {
            if rest.is_empty() || rest.starts_with(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
                return true;
            }
        }
    }
    false
}

/// Applies non-overlapping edits cleanly, deduplicating/discarding any inner edits covered by a
/// wider composite edit while preserving zero-width insertions that precede a replacement at the
/// same start offset (e.g. `_1: ` inserted right before `?` -> `(`).
fn apply_edits(src: &str, mut edits: Vec<Edit>) -> (String, Vec<Segment>) {
    // Sort by start ascending; at the same start offset, wider non-empty replacements come first
    // unless a zero-width insertion should precede a leaf replacement — track insertion vs wider
    // composite cleanly by checking whether a non-empty edit strictly contains or covers it.
    edits.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| (a.start != a.end).cmp(&(b.start != b.end)))
            .then_with(|| b.end.cmp(&a.end))
    });
    let mut clean: Vec<Edit> = Vec::with_capacity(edits.len());
    for e in edits {
        if e.start > src.len() || e.end > src.len() || e.start > e.end {
            continue;
        }
        if let Some(prev) = clean.last()
            && e.start < prev.end
        {
            // Covered by or overlapping an earlier wider edit.
            continue;
        }
        if let Some(prev) = clean.last_mut()
            && e.start == prev.start
            && e.end == prev.end
        {
            if e.start == e.end {
                prev.text.push_str(&e.text);
            }
            continue;
        }
        clean.push(e);
    }
    let mut out = String::with_capacity(src.len() + 64);
    let mut segments = Vec::with_capacity(clean.len());
    let mut cursor = 0usize;
    for e in clean {
        out.push_str(&src[cursor..e.start]);
        let ts_start = out.len();
        out.push_str(&e.text);
        let ts_end = out.len();
        // Only record segments where text actually changed.
        if &src[e.start..e.end] != e.text.as_str() {
            segments.push(Segment { orig_start: e.start, orig_end: e.end, ts_start, ts_end });
        }
        cursor = e.end;
    }
    out.push_str(&src[cursor..]);
    (out, segments)
}

/// Applies edits whose byte offsets are relative to `src` onto a sub-slice `range`, returning the
/// rewritten substring for `range`.
fn render_slice(src: &str, range: Range<usize>, edits: &[Edit]) -> String {
    let mut sub: Vec<Edit> = edits
        .iter()
        .filter(|e| e.start >= range.start && e.end <= range.end)
        .map(|e| Edit { start: e.start - range.start, end: e.end - range.start, text: e.text.clone() })
        .collect();
    sub.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
    apply_edits(&src[range], sub).0
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokKind {
    Ident,
    Number,
    String,
    Template,
    Regex,
    Punct,
    ExactOpen,
    ExactClose,
    PercentChecks,
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: TokKind,
    start: usize,
    end: usize,
    line_before: bool,
}

impl Tok {
    fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') || b >= 0x80
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || b >= 0x80
}

enum Frame {
    /// Inside `${ ... }` of a template literal (tracks nested `{}` depth).
    TemplateExpr(usize),
    /// Inside `{ ... }` of a JSX attribute or child expression.
    JsxExpr(usize),
    /// Inside JSX children between `<Tag>` and `</Tag>`.
    JsxChildren,
}

fn lex(src: &str) -> (Vec<Tok>, Vec<Edit>) {
    let mut toks = Vec::new();
    let mut edits = Vec::new();
    lex_range(src, 0, src.len(), &mut toks, &mut edits);
    (toks, edits)
}

fn lex_range(src: &str, from: usize, limit: usize, toks: &mut Vec<Tok>, edits: &mut Vec<Edit>) {
    let b = src.as_bytes();
    let mut i = from;
    if from == 0 {
        if src.starts_with('\u{feff}') {
            i = '\u{feff}'.len_utf8();
        }
        if i + 1 < limit && b[i] == b'#' && b[i + 1] == b'!' {
            while i < limit && b[i] != b'\n' {
                i += 1;
            }
        }
    }
    let mut frames: Vec<Frame> = Vec::new();
    // Track parentheses that close `if (...)`, `while (...)`, `for (...)`, `with (...)`
    // so `/regex/` right after `)` is recognized as a regex literal.
    let mut paren_stack: Vec<bool> = Vec::new();
    let mut after_stmt_paren = false;
    let mut line_before = false;

    while i < limit {
        // Inside JSX children: skip text until `{` or `<`.
        if matches!(frames.last(), Some(Frame::JsxChildren)) {
            while i < limit && b[i] != b'{' && b[i] != b'<' {
                if b[i] == b'\n' {
                    line_before = true;
                }
                i += 1;
            }
            if i >= limit {
                break;
            }
            if b[i] == b'{' {
                i += 1;
                frames.push(Frame::JsxExpr(0));
                continue;
            }
            // b[i] == b'<'
            if i + 1 < limit && b[i + 1] == b'/' {
                // Closing tag `</...>` or `</>`
                i += 2;
                while i < limit && b[i] != b'>' {
                    i += 1;
                }
                if i < limit {
                    i += 1;
                }
                frames.pop();
                after_stmt_paren = false;
                continue;
            }
            // Nested JSX element or fragment
            if let Some(next) = scan_jsx_open_tag(src, i, limit, toks, edits, &mut frames) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }

        // Skip whitespace
        while i < limit && b[i].is_ascii_whitespace() {
            if b[i] == b'\n' {
                line_before = true;
            }
            i += 1;
        }
        if i >= limit {
            break;
        }

        // Line comment
        if i + 1 < limit && b[i] == b'/' && b[i + 1] == b'/' {
            while i < limit && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (and Flow comment-type unwrapping!)
        if i + 1 < limit && b[i] == b'/' && b[i + 1] == b'*' {
            let start = i;
            let Some(rel) = src[i + 2..limit].find("*/") else { break };
            let inner_end = i + 2 + rel;
            let end = inner_end + 2;
            let after_open = &src[start + 2..inner_end];
            if after_open.starts_with("::") && !after_open.starts_with(":::") {
                edits.push(Edit { start, end: start + 4, text: "    ".into() });
                edits.push(Edit { start: inner_end, end, text: "  ".into() });
                lex_range(src, start + 4, inner_end, toks, edits);
            } else if after_open.starts_with(':') && !after_open.starts_with(":*") && !after_open.starts_with("::") {
                edits.push(Edit { start, end: start + 2, text: "  ".into() });
                edits.push(Edit { start: inner_end, end, text: "  ".into() });
                lex_range(src, start + 2, inner_end, toks, edits);
            } else if let Some(rest) = after_open.strip_prefix("flow-include")
                && rest.starts_with(char::is_whitespace)
            {
                let prefix_len = 2 + "flow-include".len();
                edits.push(Edit { start, end: start + prefix_len, text: " ".repeat(prefix_len) });
                edits.push(Edit { start: inner_end, end, text: "  ".into() });
                lex_range(src, start + prefix_len, inner_end, toks, edits);
            } else if src[start..end].contains('\n') {
                line_before = true;
            }
            i = end;
            continue;
        }

        // Closing `}` for template `${ ... }` or JSX `{ ... }`
        if b[i] == b'}' {
            match frames.last_mut() {
                Some(Frame::TemplateExpr(depth)) if *depth == 0 => {
                    frames.pop();
                    // Continue scanning the template literal tail after `}`
                    let start = i;
                    i = scan_template_tail(src, i + 1, limit, &mut frames);
                    toks.push(Tok { kind: TokKind::Template, start, end: i, line_before });
                    line_before = false;
                    after_stmt_paren = false;
                    continue;
                }
                Some(Frame::TemplateExpr(depth)) => {
                    *depth -= 1;
                }
                Some(Frame::JsxExpr(depth)) if *depth == 0 => {
                    frames.pop();
                    i += 1;
                    line_before = false;
                    after_stmt_paren = false;
                    continue;
                }
                Some(Frame::JsxExpr(depth)) => {
                    *depth -= 1;
                }
                _ => {}
            }
        } else if b[i] == b'{' {
            match frames.last_mut() {
                Some(Frame::TemplateExpr(depth)) | Some(Frame::JsxExpr(depth)) => *depth += 1,
                _ => {}
            }
        }

        let start = i;
        let prev = toks.last().copied();
        let expr_start = after_stmt_paren || prev_allows_expr(src, prev);

        // JSX in expression position (`<>` or `<Ident ...>` that is NOT a generic arrow `<T>(...) =>`)
        if b[i] == b'<'
            && expr_start
            && is_jsx_start(src, i, limit)
            && let Some(next) = scan_jsx_open_tag(src, i, limit, toks, edits, &mut frames)
        {
            // Push a synthetic placeholder token representing the JSX value so following `/` is division.
            toks.push(Tok { kind: TokKind::String, start, end: start, line_before });
            line_before = false;
            after_stmt_paren = false;
            i = next;
            continue;
        }

        // Regex literal
        if b[i] == b'/' && expr_start && let Some(end) = scan_regex(b, i, limit) {
            toks.push(Tok { kind: TokKind::Regex, start, end, line_before });
            line_before = false;
            after_stmt_paren = false;
            i = end;
            continue;
        }

        // String literal
        if b[i] == b'\'' || b[i] == b'"' {
            let q = b[i];
            i += 1;
            while i < limit && b[i] != q && b[i] != b'\n' {
                if b[i] == b'\\' && i + 1 < limit {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < limit && b[i] == q {
                i += 1;
            }
            toks.push(Tok { kind: TokKind::String, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Template literal
        if b[i] == b'`' {
            i = scan_template_tail(src, i + 1, limit, &mut frames);
            toks.push(Tok { kind: TokKind::Template, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Number literal
        if b[i].is_ascii_digit() || (b[i] == b'.' && i + 1 < limit && b[i + 1].is_ascii_digit()) {
            i = scan_number(b, i, limit);
            toks.push(Tok { kind: TokKind::Number, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Identifier / keyword
        if is_ident_start(b[i]) {
            i += 1;
            while i < limit && is_ident_continue(b[i]) {
                i += 1;
            }
            toks.push(Tok { kind: TokKind::Ident, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Flow `%checks`
        if b[i] == b'%'
            && src[i + 1..limit].starts_with("checks")
            && (i + 7 >= limit || !is_ident_continue(b[i + 7]))
        {
            i += 7;
            toks.push(Tok { kind: TokKind::PercentChecks, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Flow exact object delimiters `{|` and `|}`
        if i + 1 < limit && b[i] == b'{' && b[i + 1] == b'|' {
            i += 2;
            toks.push(Tok { kind: TokKind::ExactOpen, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }
        if i + 1 < limit && b[i] == b'|' && b[i + 1] == b'}' {
            i += 2;
            toks.push(Tok { kind: TokKind::ExactClose, start, end: i, line_before });
            line_before = false;
            after_stmt_paren = false;
            continue;
        }

        // Multi-char punctuators
        let len = punct_len(&b[i..limit]);
        let end = i + len;
        let punct = &src[start..end];
        if punct == "(" {
            let is_stmt = prev.is_some_and(|p| p.kind == TokKind::Ident && matches!(p.text(src), "if" | "while" | "for" | "with"));
            paren_stack.push(is_stmt);
            after_stmt_paren = false;
        } else if punct == ")" {
            after_stmt_paren = paren_stack.pop().unwrap_or(false);
        } else {
            after_stmt_paren = false;
        }
        toks.push(Tok { kind: TokKind::Punct, start, end, line_before });
        line_before = false;
        i = end;
    }
}

fn punct_len(b: &[u8]) -> usize {
    if b.len() >= 4 && &b[..4] == b">>>=" {
        return 4;
    }
    if b.len() >= 3
        && matches!(
            &b[..3],
            b"..." | b"===" | b"!==" | b">>>" | b"<<=" | b">>=" | b"**=" | b"&&=" | b"||=" | b"??="
        )
    {
        return 3;
    }
    if b.len() >= 2
        && matches!(
            &b[..2],
            b"=>" | b"?." | b"??" | b"&&" | b"||" | b"==" | b"!=" | b"<=" | b">=" | b"++" | b"--" | b"<<" | b">>" | b"**" | b"+=" | b"-=" | b"*=" | b"/=" | b"%=" | b"&=" | b"|=" | b"^="
        )
    {
        return 2;
    }
    1
}

fn scan_number(b: &[u8], mut i: usize, limit: usize) -> usize {
    if b[i] == b'0' && i + 1 < limit && matches!(b[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O') {
        i += 2;
        while i < limit && (b[i].is_ascii_hexdigit() || b[i] == b'_') {
            i += 1;
        }
    } else {
        while i < limit && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
        if i < limit && b[i] == b'.' {
            i += 1;
            while i < limit && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
        }
        if i < limit && matches!(b[i], b'e' | b'E') {
            i += 1;
            if i < limit && matches!(b[i], b'+' | b'-') {
                i += 1;
            }
            while i < limit && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
        }
    }
    if i < limit && b[i] == b'n' {
        i += 1;
    }
    i
}

fn scan_template_tail(src: &str, mut i: usize, limit: usize, frames: &mut Vec<Frame>) -> usize {
    let b = src.as_bytes();
    while i < limit {
        match b[i] {
            b'\\' if i + 1 < limit => i += 2,
            b'`' => return i + 1,
            b'$' if i + 1 < limit && b[i + 1] == b'{' => {
                frames.push(Frame::TemplateExpr(0));
                return i + 2;
            }
            _ => i += 1,
        }
    }
    limit
}

fn scan_regex(b: &[u8], start: usize, limit: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut in_class = false;
    while i < limit {
        match b[i] {
            b'\n' | b'\r' => return None,
            b'\\' if i + 1 < limit => i += 2,
            b'[' => {
                in_class = true;
                i += 1;
            }
            b']' => {
                in_class = false;
                i += 1;
            }
            b'/' if !in_class => {
                i += 1;
                while i < limit && b[i].is_ascii_alphabetic() {
                    i += 1;
                }
                return Some(i);
            }
            _ => i += 1,
        }
    }
    None
}

fn prev_allows_expr(src: &str, prev: Option<Tok>) -> bool {
    let Some(p) = prev else { return true };
    match p.kind {
        TokKind::ExactOpen => true,
        TokKind::Punct => !matches!(p.text(src), ")" | "]" | "}" | "++" | "--"),
        TokKind::Ident => matches!(
            p.text(src),
            "return" | "throw" | "case" | "delete" | "void" | "typeof" | "yield" | "await" | "in" | "instanceof" | "of" | "new" | "else" | "do" | "export" | "default"
        ),
        _ => false,
    }
}

/// Decides whether `<` at `start` (already known to be in expression position) starts a JSX element
/// or fragment rather than a Flow generic arrow `<T>(x: T) => ...`.
fn is_jsx_start(src: &str, start: usize, limit: usize) -> bool {
    let b = src.as_bytes();
    let i = start + 1;
    if i >= limit {
        return false;
    }
    if b[i] == b'>' {
        return true; // `<>` fragment
    }
    if !is_ident_start(b[i]) {
        return false;
    }
    // Check if this looks like a generic arrow `<...>(...) =>` or `<...>(...): Ret =>`.
    if looks_like_generic_arrow(src, start, limit) {
        return false;
    }
    // JSX tag name followed by whitespace, `>`, `/`, `.`, `:`, or `<` (type args on JSX tag).
    let mut j = i + 1;
    while j < limit && (is_ident_continue(b[j]) || matches!(b[j], b'-' | b'.' | b':')) {
        j += 1;
    }
    if j >= limit {
        return false;
    }
    if b[j] == b'>' || b[j] == b'/' || b[j].is_ascii_whitespace() {
        return true;
    }
    // `<Comp<Type> ...>`
    if b[j] == b'<'
        && let Some(gt) = skip_balanced_angles(b, j, limit)
    {
        let mut k = gt + 1;
        while k < limit && b[k].is_ascii_whitespace() {
            k += 1;
        }
        return k < limit && (b[k] == b'>' || b[k] == b'/' || is_ident_start(b[k]) || b[k] == b'{');
    }
    false
}

/// Checks if `<...>` at `start` is immediately followed by `(...) =>` or `(...): ... =>`.
fn looks_like_generic_arrow(src: &str, start: usize, limit: usize) -> bool {
    let b = src.as_bytes();
    let Some(gt) = skip_balanced_angles(b, start, limit) else { return false };
    let mut i = gt + 1;
    while i < limit && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= limit || b[i] != b'(' {
        return false;
    }
    let Some(rparen) = skip_balanced_parens(b, i, limit) else { return false };
    let mut j = rparen + 1;
    while j < limit && b[j].is_ascii_whitespace() {
        j += 1;
    }
    if j + 1 < limit && b[j] == b'=' && b[j + 1] == b'>' {
        return true;
    }
    if j < limit && b[j] == b':' {
        // Scan until `=>` at depth 0 (bounded to avoid scanning whole file).
        let mut depth = 0i32;
        let mut k = j + 1;
        let end = (k + 512).min(limit);
        while k < end {
            match b[k] {
                b'(' | b'[' | b'{' | b'<' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                b'>' if k > 0 && b[k - 1] == b'=' => {
                    if depth == 0 {
                        return true;
                    }
                }
                b'>' => {
                    depth = (depth - 1).max(0);
                }
                b';' if depth == 0 => return false,
                _ => {}
            }
            k += 1;
        }
    }
    false
}

fn skip_balanced_angles(b: &[u8], start: usize, limit: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < limit {
        match b[i] {
            b'<' => depth += 1,
            b'>' => {
                if i > 0 && b[i - 1] == b'=' {
                    i += 1;
                    continue;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < limit && b[i] != q && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b';' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

fn skip_balanced_parens(b: &[u8], start: usize, limit: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < limit {
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < limit && b[i] != q && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Scans a JSX opening tag `<Tag ...>` or `<>`, lexing any `{expr}` attributes and `<TypeArgs>`
/// so Flow syntax inside them is translated, and pushing `Frame::JsxChildren` unless self-closing.
fn scan_jsx_open_tag(src: &str, start: usize, limit: usize, toks: &mut Vec<Tok>, edits: &mut Vec<Edit>, frames: &mut Vec<Frame>) -> Option<usize> {
    let b = src.as_bytes();
    let mut i = start + 1;
    if i < limit && b[i] == b'>' {
        frames.push(Frame::JsxChildren);
        return Some(i + 1);
    }
    // Tag name
    while i < limit && (is_ident_continue(b[i]) || matches!(b[i], b'-' | b'.' | b':')) {
        i += 1;
    }
    // Optional JSX type arguments `<Comp<FlowType> ...>`
    if i < limit && b[i] == b'<'
        && let Some(gt) = skip_balanced_angles(b, i, limit)
    {
        // Emit dummy `id<TypeArgs>()`-like tokens? Even better: lex inner type tokens directly
        // surrounded by `<` and `>` preceded by the tag name ident so the rewriter handles them!
        toks.push(Tok { kind: TokKind::Ident, start: start + 1, end: i, line_before: false });
        lex_range(src, i, gt + 1, toks, edits);
        // Synthetic `(` `)` marker? No, rewriter checks JSX type args or `<` after ident!
        // Actually, rewrite the type arguments immediately on the sub-range!
        rewrite_type_arg_slice(src, i, gt + 1, edits);
        i = gt + 1;
    }
    // Attributes
    while i < limit {
        while i < limit && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= limit {
            return Some(limit);
        }
        if b[i] == b'>' {
            frames.push(Frame::JsxChildren);
            return Some(i + 1);
        }
        if i + 1 < limit && b[i] == b'/' && b[i + 1] == b'>' {
            return Some(i + 2);
        }
        if b[i] == b'/' && i + 1 < limit && b[i + 1] == b'/' {
            while i < limit && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i] == b'/' && i + 1 < limit && b[i + 1] == b'*' {
            if let Some(rel) = src[i + 2..limit].find("*/") {
                i = i + 2 + rel + 2;
                continue;
            }
            return Some(limit);
        }
        if b[i] == b'{' {
            let end = find_matching_brace(b, i, limit).unwrap_or(limit);
            // Lex & rewrite expression inside `{ ... }`
            let (inner_toks, inner_edits) = {
                let mut t = Vec::new();
                let mut e = Vec::new();
                lex_range(src, i + 1, end, &mut t, &mut e);
                (t, e)
            };
            edits.extend(inner_edits);
            let mut rw = Rewriter { src, toks: &inner_toks, edits: Vec::new(), mode: Mode::Engine { include_prelude: false }, remaining: Vec::new() };
            rw.rewrite_program();
            edits.extend(rw.edits);
            i = (end + 1).min(limit);
            continue;
        }
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            while i < limit && b[i] != q {
                i += 1;
            }
            i = (i + 1).min(limit);
            continue;
        }
        // Attribute name or `=`
        i += 1;
    }
    Some(limit)
}

fn find_matching_brace(b: &[u8], start: usize, limit: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < limit {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < limit && b[i] != q && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'`' => {
                i += 1;
                while i < limit && b[i] != b'`' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'/' if i + 1 < limit && b[i + 1] == b'/' => {
                while i < limit && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < limit && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < limit && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn rewrite_type_arg_slice(src: &str, start: usize, end: usize, edits: &mut Vec<Edit>) {
    let mut t = Vec::new();
    let mut e = Vec::new();
    lex_range(src, start, end, &mut t, &mut e);
    edits.extend(e);
    let mut rw = Rewriter { src, toks: &t, edits: Vec::new(), mode: Mode::Engine { include_prelude: false }, remaining: Vec::new() };
    if !t.is_empty() && rw.is_punct(0, "<") {
        rw.rewrite_type_args(0);
    }
    edits.extend(rw.edits);
}

// ---------------------------------------------------------------------------
// Rewriter
// ---------------------------------------------------------------------------

struct Rewriter<'a> {
    src: &'a str,
    toks: &'a [Tok],
    edits: Vec<Edit>,
    mode: Mode,
    remaining: Vec<String>,
}

impl<'a> Rewriter<'a> {
    fn len(&self) -> usize {
        self.toks.len()
    }

    fn text(&self, i: usize) -> &'a str {
        self.toks.get(i).map_or("", |t| t.text(self.src))
    }

    fn kind(&self, i: usize) -> Option<TokKind> {
        self.toks.get(i).map(|t| t.kind)
    }

    fn is_ident(&self, i: usize, word: &str) -> bool {
        self.kind(i) == Some(TokKind::Ident) && self.text(i) == word
    }

    fn is_punct(&self, i: usize, p: &str) -> bool {
        self.kind(i) == Some(TokKind::Punct) && self.text(i) == p
    }

    fn line_before(&self, i: usize) -> bool {
        self.toks.get(i).is_some_and(|t| t.line_before)
    }

    fn edit(&mut self, start: usize, end: usize, text: impl Into<String>) {
        self.edits.push(Edit { start, end, text: text.into() });
    }

    fn replace_tok(&mut self, i: usize, text: impl Into<String>) {
        let t = self.toks[i];
        self.edit(t.start, t.end, text);
    }

    fn erase_tok(&mut self, i: usize) {
        let t = self.toks[i];
        self.edit(t.start, t.end, " ".repeat(t.end - t.start));
    }

    /// Walks all tokens in a program or block, dispatching declarations, statements, and expressions.
    fn rewrite_program(&mut self) {
        self.rewrite_range(0, self.len(), false);
    }

    fn rewrite_range(&mut self, mut i: usize, end: usize, in_ambient: bool) {
        while i < end {
            let next = self.rewrite_item(i, end, in_ambient);
            debug_assert!(next > i, "Rewriter failed to advance at token {i}: {:?}", self.toks.get(i));
            i = next.max(i + 1);
        }
    }

    fn stmt_start(&self, i: usize) -> bool {
        if i == 0 {
            return true;
        }
        let prev = self.toks[i - 1];
        if prev.kind == TokKind::Punct && matches!(prev.text(self.src), ";" | "{" | "}") {
            return true;
        }
        if prev.kind == TokKind::Ident && matches!(prev.text(self.src), "export" | "default" | "declare" | "else" | "do") {
            return true;
        }
        self.line_before(i) && !(prev.kind == TokKind::Punct && matches!(prev.text(self.src), "." | "?." | "," | ":" | "=" | "+" | "-" | "*" | "/" | "?" | "&&" | "||" | "??" | "(" | "["))
    }

    fn rewrite_item(&mut self, i: usize, limit: usize, in_ambient: bool) -> usize {
        if i >= limit {
            return limit;
        }
        // Statement-level Flow declarations
        if self.stmt_start(i) {
            if self.is_ident(i, "declare") {
                return self.rewrite_declare(i, limit);
            }
            if self.is_ident(i, "import") {
                return self.rewrite_import(i, limit);
            }
            if self.is_ident(i, "export") {
                return self.rewrite_export(i, limit, in_ambient);
            }
            if self.is_ident(i, "opaque") && i + 1 < limit && self.is_ident(i + 1, "type") && !self.line_before(i + 1) {
                return self.rewrite_opaque_type(i, limit, false);
            }
            if self.is_ident(i, "type") && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Ident) && !self.line_before(i + 1) {
                let mut k = i + 2;
                if k < limit && self.is_punct(k, "<") {
                    k = self.skip_angles(k, limit);
                }
                if k < limit && self.is_punct(k, "=") {
                    return self.rewrite_type_alias(i, limit);
                }
            }
            if self.is_ident(i, "interface") && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Ident) && !self.line_before(i + 1) {
                return self.rewrite_interface(i, limit);
            }
            if self.is_ident(i, "enum") && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Ident) && !self.line_before(i + 1) {
                return self.rewrite_enum(i, limit, false);
            }
            if self.is_ident(i, "component") && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Ident) && !self.line_before(i + 1) {
                return self.rewrite_component(i, limit, in_ambient);
            }
            if self.is_ident(i, "hook") && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Ident) && !self.line_before(i + 1) {
                return self.rewrite_hook(i, limit);
            }
            if self.is_ident(i, "const") || self.is_ident(i, "let") || self.is_ident(i, "var") {
                return self.rewrite_var_decl(i, limit, false);
            }
        }

        // `for (const x: T of/in ...)` — strip type annotation on loop variable
        if self.is_ident(i, "for") {
            return self.rewrite_for(i, limit);
        }

        // `catch (e: Type)` — TS only permits `any` or `unknown`
        if self.is_ident(i, "catch") {
            return self.rewrite_catch(i, limit);
        }

        // `function` declaration or expression (including `async function`)
        if self.is_ident(i, "function") {
            return self.rewrite_function(i, limit, false);
        }

        // `class` declaration or expression
        if self.is_ident(i, "class") {
            return self.rewrite_class(i, limit, in_ambient);
        }

        // Generic arrow function `<T>(x: T): R => ...`
        if self.is_punct(i, "<") && self.is_generic_arrow_at(i, limit) {
            return self.rewrite_generic_arrow(i, limit);
        }

        // Parenthesized expression: arrow function `(...) =>` OR Flow type cast `(expr: Type)`
        if self.is_punct(i, "(") {
            return self.rewrite_paren(i, limit);
        }

        // Explicit type arguments on a call / `new` / tagged template: `foo<?string>(x)`
        if self.is_punct(i, "<") && self.is_call_type_args(i, limit) {
            return self.rewrite_type_args(i);
        }

        // Object literal method / getter / setter inside `{ ... }`
        if self.is_punct(i, "{") {
            return self.rewrite_brace_block(i, limit, in_ambient);
        }

        i + 1
    }

    // -- `declare` statements ------------------------------------------------

    fn rewrite_declare(&mut self, i: usize, limit: usize) -> usize {
        let mut j = i + 1;
        if j >= limit || self.line_before(j) {
            return i + 1;
        }
        // `declare module.exports: Type;`
        if self.is_ident(j, "module") && j + 3 < limit && self.is_punct(j + 1, ".") && self.is_ident(j + 2, "exports") && self.is_punct(j + 3, ":") {
            let type_start = j + 4;
            let type_end = self.rewrite_type(type_start, limit, false);
            let ty_str = render_slice(self.src, self.toks[type_start].start..self.toks[type_end - 1].end, &self.edits);
            let semi = if type_end < limit && self.is_punct(type_end, ";") { type_end + 1 } else { type_end };
            self.edit(self.toks[i].start, self.toks[semi - 1].end, format!("declare const __flow_exports: {ty_str}; export = __flow_exports;"));
            return semi;
        }
        // `declare module 'name' { ... }`
        if self.is_ident(j, "module") && j + 1 < limit && self.kind(j + 1) == Some(TokKind::String) {
            let k = j + 2;
            if k < limit && self.is_punct(k, "{") {
                let close = self.find_matching(k, limit, "{", "}");
                self.rewrite_range(k + 1, close, true);
                return (close + 1).min(limit);
            }
            return k;
        }
        // `declare export ...`
        if self.is_ident(j, "export") {
            let exp = j;
            j += 1;
            if j >= limit {
                return j;
            }
            // `declare export * from '...'` or `declare export { ... }`
            if self.is_punct(j, "*") || self.is_punct(j, "{") {
                self.erase_tok(i);
                return self.rewrite_export(exp, limit, true);
            }
            // `declare export type ...`
            if self.is_ident(j, "type") {
                self.erase_tok(i);
                return self.rewrite_type_alias(j, limit);
            }
            // `declare export opaque type ...`
            if self.is_ident(j, "opaque") && j + 1 < limit && self.is_ident(j + 1, "type") {
                self.erase_tok(i);
                return self.rewrite_opaque_type(j, limit, true);
            }
            // `declare export interface ...`
            if self.is_ident(j, "interface") {
                self.erase_tok(i);
                return self.rewrite_interface(j, limit);
            }
            // `declare export default ...`
            if self.is_ident(j, "default") {
                return self.rewrite_declare_export_default(i, j + 1, limit);
            }
            // `declare export component ...` / `declare export hook ...`
            if self.is_ident(j, "component") {
                self.edit(self.toks[i].start, self.toks[exp].end, "export declare");
                return self.rewrite_component(j, limit, true);
            }
            if self.is_ident(j, "hook") {
                self.edit(self.toks[i].start, self.toks[exp].end, "export declare");
                return self.rewrite_hook(j, limit);
            }
            // `declare export var/let/const/function/class` -> `export declare ...`
            self.edit(self.toks[i].start, self.toks[exp].end, "export declare");
            if self.is_ident(j, "function") {
                return self.rewrite_function(j, limit, false);
            }
            if self.is_ident(j, "class") {
                return self.rewrite_class(j, limit, true);
            }
            if self.is_ident(j, "var") || self.is_ident(j, "let") || self.is_ident(j, "const") {
                return self.rewrite_var_decl(j, limit, false);
            }
            return j;
        }
        // `declare opaque type ...`
        if self.is_ident(j, "opaque") && j + 1 < limit && self.is_ident(j + 1, "type") {
            self.erase_tok(i);
            return self.rewrite_opaque_type(j, limit, true);
        }
        // `declare type ...` / `declare interface ...`
        if self.is_ident(j, "type") {
            self.erase_tok(i);
            return self.rewrite_type_alias(j, limit);
        }
        if self.is_ident(j, "interface") {
            self.erase_tok(i);
            return self.rewrite_interface(j, limit);
        }
        if self.is_ident(j, "function") {
            return self.rewrite_function(j, limit, false);
        }
        if self.is_ident(j, "class") {
            return self.rewrite_class(j, limit, true);
        }
        if self.is_ident(j, "hook") {
            return self.rewrite_hook(j, limit);
        }
        if self.is_ident(j, "component") {
            return self.rewrite_component(j, limit, true);
        }
        if self.is_ident(j, "var") && j + 2 < limit && self.is_ident(j + 1, "exports") && self.is_punct(j + 2, ":") {
            let type_start = j + 3;
            let type_end = self.rewrite_type(type_start, limit, false);
            let ty_str = render_slice(self.src, self.toks[type_start].start..self.toks[type_end - 1].end, &self.edits);
            let semi = if type_end < limit && self.is_punct(type_end, ";") { type_end + 1 } else { type_end };
            self.edit(self.toks[i].start, self.toks[semi - 1].end, format!("declare const __flow_exports: {ty_str}; export = __flow_exports;"));
            return semi;
        }
        if self.is_ident(j, "var") || self.is_ident(j, "let") || self.is_ident(j, "const") {
            return self.rewrite_var_decl(j, limit, false);
        }
        i + 1
    }

    fn rewrite_declare_export_default(&mut self, decl_i: usize, after_default: usize, limit: usize) -> usize {
        if after_default >= limit {
            return limit;
        }
        if self.is_ident(after_default, "function") {
            self.erase_tok(decl_i);
            // `export default declare function` is invalid in TS; use `export default function` in ambient or `declare function ...`
            return self.rewrite_function(after_default, limit, false);
        }
        if self.is_ident(after_default, "class") {
            self.erase_tok(decl_i);
            return self.rewrite_class(after_default, limit, true);
        }
        // `declare export default <Type>;`
        let type_end = self.rewrite_type(after_default, limit, false);
        if type_end > after_default {
            let ty_str = render_slice(self.src, self.toks[after_default].start..self.toks[type_end - 1].end, &self.edits);
            let semi = if type_end < limit && self.is_punct(type_end, ";") { type_end + 1 } else { type_end };
            self.edit(self.toks[decl_i].start, self.toks[semi - 1].end, format!("declare const __flow_default: {ty_str}; export default __flow_default;"));
            return semi;
        }
        after_default
    }

    // -- `import` / `export` -------------------------------------------------

    fn rewrite_import(&mut self, i: usize, limit: usize) -> usize {
        let j = i + 1;
        if j >= limit {
            return limit;
        }
        // `import typeof ...`
        if self.is_ident(j, "typeof") {
            return self.rewrite_import_typeof(i, limit);
        }
        // `import { type A, typeof B, C } from 'mod'`
        let mut k = j;
        if self.is_ident(k, "type") {
            k += 1;
        }
        // Optional default import before `{`
        if k < limit && self.kind(k) == Some(TokKind::Ident) {
            k += 1;
            if k < limit && self.is_punct(k, ",") {
                k += 1;
            }
        }
        if k < limit && self.is_punct(k, "{") {
            let close = self.find_matching(k, limit, "{", "}");
            let mut has_typeof = false;
            let mut m = k + 1;
            while m < close {
                if self.is_ident(m, "typeof") {
                    has_typeof = true;
                    break;
                }
                m += 1;
            }
            if has_typeof {
                return self.rewrite_import_mixed_typeof(i, k, close, limit);
            }
            return (close + 1).min(limit);
        }
        i + 1
    }

    fn rewrite_import_typeof(&mut self, i: usize, limit: usize) -> usize {
        // Find `from` and module specifier string
        let mut k = i + 2;
        while k < limit && !self.is_ident(k, "from") && !self.is_punct(k, ";") {
            k += 1;
        }
        if k + 1 >= limit || !self.is_ident(k, "from") || self.kind(k + 1) != Some(TokKind::String) {
            return i + 1;
        }
        let mod_str = self.text(k + 1);
        let stmt_end = if k + 2 < limit && self.is_punct(k + 2, ";") { k + 3 } else { k + 2 };
        let spec_start = i + 2;
        let mut repl = String::new();
        if self.is_punct(spec_start, "*") && spec_start + 2 < k && self.is_ident(spec_start + 1, "as") {
            let local = self.text(spec_start + 2);
            repl = format!("import type * as __flow_typeof_{local} from {mod_str}; type {local} = typeof __flow_typeof_{local};");
        } else if self.is_punct(spec_start, "{") {
            let close = self.find_matching(spec_start, k, "{", "}");
            let mut items = Vec::new();
            let mut aliases = Vec::new();
            let mut m = spec_start + 1;
            while m < close {
                if self.kind(m) == Some(TokKind::Ident) {
                    let imported = self.text(m);
                    let (local, next) = if m + 2 < close && self.is_ident(m + 1, "as") && self.kind(m + 2) == Some(TokKind::Ident) {
                        (self.text(m + 2), m + 3)
                    } else {
                        (imported, m + 1)
                    };
                    items.push(format!("{imported} as __flow_typeof_{local}"));
                    aliases.push(format!("type {local} = typeof __flow_typeof_{local};"));
                    m = next;
                } else {
                    m += 1;
                }
            }
            repl = format!("import type {{ {} }} from {mod_str}; {}", items.join(", "), aliases.join(" "));
        } else if self.kind(spec_start) == Some(TokKind::Ident) {
            let local = self.text(spec_start);
            repl = format!("import type {{ default as __flow_typeof_{local} }} from {mod_str}; type {local} = typeof __flow_typeof_{local};");
        }
        if !repl.is_empty() {
            self.edit(self.toks[i].start, self.toks[stmt_end - 1].end, repl);
        }
        stmt_end
    }

    fn rewrite_import_mixed_typeof(&mut self, _i: usize, open: usize, close: usize, limit: usize) -> usize {
        let mut aliases = Vec::new();
        let mut m = open + 1;
        while m < close {
            if self.is_ident(m, "typeof") && m + 1 < close && self.kind(m + 1) == Some(TokKind::Ident) {
                let imported = self.text(m + 1);
                let (local, end_tok) = if m + 3 < close && self.is_ident(m + 2, "as") && self.kind(m + 3) == Some(TokKind::Ident) {
                    (self.text(m + 3), m + 3)
                } else {
                    (imported, m + 1)
                };
                self.edit(self.toks[m].start, self.toks[end_tok].end, format!("type {imported} as __flow_typeof_{local}"));
                aliases.push(format!("type {local} = typeof __flow_typeof_{local};"));
                m = end_tok + 1;
            } else {
                m += 1;
            }
        }
        // Find end of import statement to append the `type X = typeof __flow_typeof_X;` aliases on the same line.
        let mut k = close + 1;
        if k < limit && self.is_ident(k, "from") && k + 1 < limit && self.kind(k + 1) == Some(TokKind::String) {
            k += 2;
            if k < limit && self.is_punct(k, ";") {
                k += 1;
            }
        }
        if !aliases.is_empty() && k > 0 {
            let pos = self.toks[k - 1].end;
            let sep = if self.is_punct(k - 1, ";") { " " } else { "; " };
            self.edit(pos, pos, format!("{sep}{}", aliases.join(" ")));
        }
        k
    }

    fn rewrite_export(&mut self, i: usize, limit: usize, in_ambient: bool) -> usize {
        let mut j = i + 1;
        if j >= limit {
            return limit;
        }
        if self.is_ident(j, "opaque") && j + 1 < limit && self.is_ident(j + 1, "type") {
            return self.rewrite_opaque_type(j, limit, in_ambient);
        }
        if self.is_ident(j, "type") && j + 1 < limit && self.kind(j + 1) == Some(TokKind::Ident) && !self.is_punct(j + 1, "{") && !self.is_punct(j + 1, "*") {
            return self.rewrite_type_alias(j, limit);
        }
        if self.is_ident(j, "interface") {
            return self.rewrite_interface(j, limit);
        }
        if self.is_ident(j, "enum") {
            return self.rewrite_enum(j, limit, true);
        }
        if self.is_ident(j, "component") {
            return self.rewrite_component(j, limit, in_ambient);
        }
        if self.is_ident(j, "hook") {
            return self.rewrite_hook(j, limit);
        }
        if self.is_ident(j, "default") {
            j += 1;
            if j < limit && self.is_ident(j, "component") {
                return self.rewrite_component(j, limit, in_ambient);
            }
            if j < limit && self.is_ident(j, "hook") {
                return self.rewrite_hook(j, limit);
            }
            if j < limit && self.is_ident(j, "enum") {
                return self.rewrite_enum(j, limit, false);
            }
            return j;
        }
        j
    }

    // -- `opaque type`, `type`, `interface`, `enum`, `component`, `hook` -----

    fn rewrite_opaque_type(&mut self, i: usize, limit: usize, ambient: bool) -> usize {
        // `opaque type Name<...>[: Super] [= Impl];`
        self.erase_tok(i); // erase `opaque`
        let mut k = i + 2; // after `opaque type`
        if k >= limit {
            return limit;
        }
        k += 1; // name
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        if k < limit && self.is_punct(k, ":") {
            let colon = k;
            let super_end = self.rewrite_type(colon + 1, limit, false);
            if super_end < limit && self.is_punct(super_end, "=") {
                // `opaque type ID: Super = Impl` -> drop `: Super`
                self.edit(self.toks[colon].start, self.toks[super_end].start, " ");
                return self.rewrite_type(super_end + 1, limit, false);
            }
            // `declare opaque type ID: Super;` -> `type ID = Super;`
            self.replace_tok(colon, " =");
            return super_end;
        }
        if k < limit && self.is_punct(k, "=") {
            return self.rewrite_type(k + 1, limit, false);
        }
        // `declare opaque type ID;` (no bound and no impl)
        if ambient && k > 0 {
            let pos = self.toks[k - 1].end;
            self.edit(pos, pos, " = any");
        }
        k
    }

    fn rewrite_type_alias(&mut self, i: usize, limit: usize) -> usize {
        let mut k = i + 2; // after `type Name`
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        if k < limit && self.is_punct(k, "=") {
            return self.rewrite_type(k + 1, limit, false);
        }
        k
    }

    fn rewrite_interface(&mut self, i: usize, limit: usize) -> usize {
        let mut k = i + 2; // after `interface Name`
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        if k < limit && self.is_ident(k, "extends") {
            k += 1;
            while k < limit && !self.is_punct(k, "{") {
                if self.is_punct(k, "<") {
                    k = self.rewrite_type_args(k);
                } else {
                    k += 1;
                }
            }
        }
        if k < limit && self.is_punct(k, "{") {
            return self.rewrite_object_type(k, limit, false);
        }
        k
    }

    fn rewrite_enum(&mut self, i: usize, limit: usize, exported: bool) -> usize {
        let name_i = i + 1;
        if name_i >= limit {
            return limit;
        }
        let name = self.text(name_i);
        let mut k = name_i + 1;
        let mut of_kind: Option<&str> = None;
        if k + 1 < limit && self.is_ident(k, "of") && self.kind(k + 1) == Some(TokKind::Ident) {
            of_kind = Some(self.text(k + 1));
            self.edit(self.toks[k].start, self.toks[k + 1].end, "");
            k += 2;
        }
        if k >= limit || !self.is_punct(k, "{") {
            return k;
        }
        let close = self.find_matching(k, limit, "{", "}");
        // Flow `enum E of boolean` or `enum E of symbol`: TS enums don't support booleans/symbols.
        if matches!(of_kind, Some("boolean" | "symbol")) {
            let mut entries = Vec::new();
            let mut m = k + 1;
            while m < close {
                if self.is_punct(m, "...") {
                    m += 1;
                    continue;
                }
                if self.kind(m) == Some(TokKind::Ident) {
                    let member = self.text(m);
                    if m + 2 < close && self.is_punct(m + 1, "=") {
                        let val = self.text(m + 2);
                        entries.push(format!("{member}: {val} as const"));
                        m += 3;
                    } else if of_kind == Some("symbol") {
                        entries.push(format!("{member}: Symbol({member:?})"));
                        m += 1;
                    } else {
                        entries.push(format!("{member}: true as const"));
                        m += 1;
                    }
                } else {
                    m += 1;
                }
            }
            let exp = if exported { "export " } else { "" };
            self.edit(
                self.toks[i].start,
                self.toks[close].end,
                format!("const {name} = {{ {} }} as const; {exp}type {name} = (typeof {name})[keyof typeof {name}];", entries.join(", ")),
            );
            return (close + 1).min(limit);
        }
        // Standard string/number Flow enum: strip trailing `...` and add `= "Name"` on defaulted string members.
        let mut m = k + 1;
        while m < close {
            if self.is_punct(m, "...") {
                self.erase_tok(m);
                m += 1;
                continue;
            }
            if self.kind(m) == Some(TokKind::Ident) {
                let member = self.text(m);
                if m + 1 < close && self.is_punct(m + 1, "=") {
                    m += 2;
                    while m < close && !self.is_punct(m, ",") {
                        m += 1;
                    }
                } else if of_kind.is_none() || of_kind == Some("string") {
                    let pos = self.toks[m].end;
                    self.edit(pos, pos, format!(" = {member:?}"));
                    m += 1;
                } else {
                    m += 1;
                }
            } else {
                m += 1;
            }
        }
        (close + 1).min(limit)
    }

    fn rewrite_hook(&mut self, i: usize, limit: usize) -> usize {
        self.replace_tok(i, "function");
        self.rewrite_function(i, limit, false)
    }

    fn rewrite_component(&mut self, i: usize, limit: usize, ambient: bool) -> usize {
        // `component Name<T>(a: string, b as c?: number = 1, ...rest: Rest) renders Foo { ... }`
        let name_i = i + 1;
        if name_i >= limit {
            return limit;
        }
        let mut k = name_i + 1;
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        if k >= limit || !self.is_punct(k, "(") {
            self.replace_tok(i, "function");
            return k;
        }
        let close = self.find_matching(k, limit, "(", ")");
        // Parse component parameters into destructuring binding + props type
        let mut bindings = Vec::new();
        let mut props = Vec::new();
        let mut rest_types = Vec::new();
        let mut m = k + 1;
        while m < close {
            let p_end = self.find_comma(m, close);
            if m < p_end {
                if self.is_punct(m, "...") {
                    let mut p = m + 1;
                    let local = if p < p_end { self.text(p) } else { "__rest" };
                    p += 1;
                    if p < p_end && self.is_punct(p, ":") {
                        let ty_end = self.rewrite_type(p + 1, p_end, false);
                        if ty_end > p + 1 {
                            rest_types.push(render_slice(self.src, self.toks[p + 1].start..self.toks[ty_end - 1].end, &self.edits));
                        }
                    }
                    bindings.push(format!("...{local}"));
                } else if self.kind(m) == Some(TokKind::Ident) || self.kind(m) == Some(TokKind::String) {
                    let prop_name = self.text(m);
                    let mut p = m + 1;
                    let mut local = prop_name;
                    if p + 1 < p_end && self.is_ident(p, "as") && self.kind(p + 1) == Some(TokKind::Ident) {
                        local = self.text(p + 1);
                        p += 2;
                    }
                    let mut opt = false;
                    if p < p_end && self.is_punct(p, "?") {
                        opt = true;
                        p += 1;
                    }
                    let mut ty_str = "any".to_owned();
                    if p < p_end && self.is_punct(p, ":") {
                        let ty_start = p + 1;
                        let ty_end = self.rewrite_type(ty_start, p_end, false);
                        if ty_end > ty_start {
                            ty_str = render_slice(self.src, self.toks[ty_start].start..self.toks[ty_end - 1].end, &self.edits);
                        }
                        p = ty_end;
                    }
                    let mut default_str = String::new();
                    if p < p_end && self.is_punct(p, "=") {
                        opt = true;
                        self.rewrite_range(p + 1, p_end, false);
                        if p + 1 < p_end {
                            default_str = format!(" = {}", render_slice(self.src, self.toks[p + 1].start..self.toks[p_end - 1].end, &self.edits));
                        }
                    }
                    let q = if opt { "?" } else { "" };
                    props.push(format!("{prop_name}{q}: {ty_str}"));
                    if prop_name == local {
                        bindings.push(format!("{local}{default_str}"));
                    } else {
                        bindings.push(format!("{prop_name}: {local}{default_str}"));
                    }
                }
            }
            m = p_end + 1;
        }
        let mut full_type = if props.is_empty() && !rest_types.is_empty() {
            rest_types.join(" & ")
        } else {
            let own = format!("{{ {} }}", props.join(", "));
            if rest_types.is_empty() { own } else { format!("{own} & {}", rest_types.join(" & ")) }
        };
        if props.is_empty() && rest_types.is_empty() {
            full_type = "{}".into();
        }
        self.replace_tok(i, "function");
        let param_sig = if ambient || bindings.is_empty() {
            format!("(__props: {full_type})")
        } else {
            format!("({{ {} }}: {full_type})", bindings.join(", "))
        };
        self.edit(self.toks[k].start, self.toks[close].end, param_sig);
        let mut after = close + 1;
        // Optional `renders ...` or `: ReturnType`
        if after < limit && self.is_ident(after, "renders") {
            let r_end = self.skip_renders(after, limit);
            self.edit(self.toks[after].start, self.toks[r_end - 1].end, ": any");
            after = r_end;
        } else if after < limit && self.is_punct(after, ":") {
            after = self.rewrite_return_type(after, limit, false);
        }
        if after < limit && self.is_punct(after, "{") {
            let body_close = self.find_matching(after, limit, "{", "}");
            self.rewrite_range(after + 1, body_close, false);
            return (body_close + 1).min(limit);
        }
        after
    }

    // -- Variables, `for`, `catch`, functions, classes -----------------------

    fn rewrite_var_decl(&mut self, i: usize, limit: usize, strip_types: bool) -> usize {
        let mut k = i + 1;
        while k < limit {
            // Skip binding pattern (`x`, `{ a, b }`, `[a, b]`)
            if self.kind(k) == Some(TokKind::Ident) {
                k += 1;
            } else if self.is_punct(k, "{") {
                k = self.find_matching(k, limit, "{", "}") + 1;
            } else if self.is_punct(k, "[") {
                k = self.find_matching(k, limit, "[", "]") + 1;
            } else {
                return k;
            }
            // Optional Flow type annotation `: Type`
            if k < limit && self.is_punct(k, ":") {
                let colon = k;
                let ty_end = self.rewrite_type(colon + 1, limit, false);
                if strip_types && ty_end > colon {
                    self.edit(self.toks[colon].start, self.toks[ty_end - 1].end, " ");
                }
                k = ty_end;
            }
            if k < limit && self.is_punct(k, "=") {
                k += 1;
                // Rewrite initializer expression up to top-level `,` or `;` or newline statement boundary
                let init_end = self.find_expr_end(k, limit);
                self.rewrite_range(k, init_end, false);
                k = init_end;
            }
            if k < limit && self.is_punct(k, ",") {
                k += 1;
                continue;
            }
            break;
        }
        k
    }

    fn find_expr_end(&self, start: usize, limit: usize) -> usize {
        let mut k = start;
        let mut depth = 0usize;
        while k < limit {
            if depth == 0 && (self.is_punct(k, ",") || self.is_punct(k, ";") || self.is_ident(k, "of") || self.is_ident(k, "in")) {
                return k;
            }
            if depth == 0 && k > start && self.stmt_start(k) {
                return k;
            }
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.kind(k) == Some(TokKind::ExactClose) {
                if depth == 0 {
                    return k;
                }
                depth -= 1;
            }
            k += 1;
        }
        limit
    }

    fn rewrite_for(&mut self, i: usize, limit: usize) -> usize {
        let mut k = i + 1;
        if k < limit && self.is_ident(k, "await") {
            k += 1;
        }
        if k >= limit || !self.is_punct(k, "(") {
            return i + 1;
        }
        let close = self.find_matching(k, limit, "(", ")");
        // Detect `for (const/let/var <pat>: <Type> of/in ...)`
        let mut is_for_of_in = false;
        let mut m = k + 1;
        let mut depth = 0usize;
        while m < close {
            if depth == 0 && self.is_punct(m, ";") {
                break;
            }
            if depth == 0 && (self.is_ident(m, "of") || self.is_ident(m, "in")) {
                is_for_of_in = true;
                break;
            }
            if self.is_punct(m, "(") || self.is_punct(m, "[") || self.is_punct(m, "{") {
                depth += 1;
            } else if self.is_punct(m, ")") || self.is_punct(m, "]") || self.is_punct(m, "}") {
                depth = depth.saturating_sub(1);
            }
            m += 1;
        }
        if is_for_of_in && k + 1 < close && (self.is_ident(k + 1, "const") || self.is_ident(k + 1, "let") || self.is_ident(k + 1, "var")) {
            let after_decl = self.rewrite_var_decl(k + 1, close, true);
            self.rewrite_range(after_decl, close, false);
        } else {
            self.rewrite_range(k + 1, close, false);
        }
        (close + 1).min(limit)
    }

    fn rewrite_catch(&mut self, i: usize, limit: usize) -> usize {
        let k = i + 1;
        if k >= limit || !self.is_punct(k, "(") {
            return i + 1;
        }
        let close = self.find_matching(k, limit, "(", ")");
        if k + 2 < close && self.is_punct(k + 2, ":") {
            let ty_start = k + 3;
            let ty_end = self.rewrite_type(ty_start, close, false);
            if ty_end > ty_start && !matches!(self.text(ty_start), "any" | "unknown" | "mixed") {
                self.edit(self.toks[ty_start].start, self.toks[ty_end - 1].end, "any");
            }
        }
        (close + 1).min(limit)
    }

    fn rewrite_function(&mut self, i: usize, limit: usize, strip_return: bool) -> usize {
        let mut k = i + 1;
        if k < limit && self.is_punct(k, "*") {
            k += 1;
        }
        if k < limit && self.kind(k) == Some(TokKind::Ident) {
            k += 1;
        }
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        if k < limit && self.is_punct(k, "(") {
            k = self.rewrite_value_params(k, limit);
        }
        if k < limit && self.is_punct(k, ":") {
            k = self.rewrite_return_type(k, limit, strip_return);
        } else if k < limit && self.is_ident(k, "renders") {
            let r_end = self.skip_renders(k, limit);
            self.edit(self.toks[k].start, self.toks[r_end - 1].end, ": any");
            k = r_end;
        }
        if k < limit && self.kind(k) == Some(TokKind::PercentChecks) {
            k = self.erase_percent_checks(k, limit);
        }
        if k < limit && self.is_punct(k, "{") {
            let close = self.find_matching(k, limit, "{", "}");
            self.rewrite_range(k + 1, close, false);
            return (close + 1).min(limit);
        }
        k
    }

    /// Rewrites value parameter list `(a: ?string, b: number = 1)` including Flow's trailing
    /// maybe-type optionality (`a: ?T` / `a: T | void` -> `a?: ...` when all later params are optional).
    fn rewrite_value_params(&mut self, open: usize, limit: usize) -> usize {
        let close = self.find_matching(open, limit, "(", ")");
        // Collect top-level parameter ranges `(start, end)`.
        let mut ranges = Vec::new();
        let mut m = open + 1;
        while m < close {
            let p_end = self.find_comma(m, close);
            if m < p_end {
                ranges.push((m, p_end));
            }
            m = p_end + 1;
        }
        // Determine which trailing params are already optional (`?`, `=`, `...`) or Flow maybe/void.
        let mut opt_flags = vec![false; ranges.len()];
        let mut add_question: Vec<Option<usize>> = vec![None; ranges.len()];
        for (idx, &(ps, pe)) in ranges.iter().enumerate() {
            if self.is_punct(ps, "...") {
                opt_flags[idx] = true;
                continue;
            }
            let mut p = ps;
            // Skip visibility / `readonly` modifiers on constructor params if any
            while p < pe && matches!(self.text(p), "public" | "private" | "protected" | "readonly") {
                p += 1;
            }
            if p < pe && self.kind(p) == Some(TokKind::Ident) && !self.is_ident(p, "this") {
                let name_tok = p;
                p += 1;
                if p < pe && self.is_punct(p, "?") {
                    opt_flags[idx] = true;
                } else if p < pe && self.is_punct(p, ":") {
                    let colon = p;
                    let ty_end = self.skip_type_in_param(colon + 1, pe);
                    let has_default = ty_end < pe && self.is_punct(ty_end, "=");
                    if has_default {
                        opt_flags[idx] = true;
                    } else if self.is_maybe_or_void_type(colon + 1, ty_end) {
                        opt_flags[idx] = true;
                        add_question[idx] = Some(name_tok);
                    }
                } else if p < pe && self.is_punct(p, "=") {
                    opt_flags[idx] = true;
                }
            } else {
                // Destructured param: check if it has `=` default
                let mut q = p;
                if q < pe && (self.is_punct(q, "{") || self.is_punct(q, "[")) {
                    let close_pat = if self.is_punct(q, "{") { self.find_matching(q, pe, "{", "}") } else { self.find_matching(q, pe, "[", "]") };
                    q = close_pat + 1;
                }
                if q < pe && self.is_punct(q, ":") {
                    q = self.skip_type_in_param(q + 1, pe);
                }
                if q < pe && self.is_punct(q, "=") {
                    opt_flags[idx] = true;
                }
            }
        }
        // Only emit `?` for params where ALL following params are optional/default/rest/maybe.
        let mut all_following_opt = true;
        for idx in (0..ranges.len()).rev() {
            if all_following_opt
                && let Some(name_tok) = add_question[idx]
                && matches!(self.mode, Mode::Engine { .. })
            {
                let pos = self.toks[name_tok].end;
                self.edit(pos, pos, "?");
            }
            all_following_opt &= opt_flags[idx];
        }
        // Rewrite each parameter's type annotation and default initializer.
        for (ps, pe) in ranges {
            let mut p = ps;
            if self.is_punct(p, "...") {
                p += 1;
            }
            while p < pe && matches!(self.text(p), "public" | "private" | "protected" | "readonly") {
                p += 1;
            }
            if p < pe && self.kind(p) == Some(TokKind::Ident) {
                p += 1;
            } else if p < pe && self.is_punct(p, "{") {
                let c = self.find_matching(p, pe, "{", "}");
                self.rewrite_range(p + 1, c, false);
                p = c + 1;
            } else if p < pe && self.is_punct(p, "[") {
                let c = self.find_matching(p, pe, "[", "]");
                self.rewrite_range(p + 1, c, false);
                p = c + 1;
            }
            if p < pe && self.is_punct(p, "?") {
                p += 1;
            }
            if p < pe && self.is_punct(p, ":") {
                p = self.rewrite_type(p + 1, pe, false);
            }
            if p < pe && self.is_punct(p, "=") {
                self.rewrite_range(p + 1, pe, false);
            }
        }
        (close + 1).min(limit)
    }

    fn skip_type_in_param(&self, mut i: usize, limit: usize) -> usize {
        let mut depth = 0usize;
        while i < limit {
            if depth == 0 && self.is_punct(i, "=") {
                return i;
            }
            if self.is_punct(i, "(") || self.is_punct(i, "[") || self.is_punct(i, "{") || self.is_punct(i, "<") || self.kind(i) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(i, ")") || self.is_punct(i, "]") || self.is_punct(i, "}") || self.is_punct(i, ">") || self.kind(i) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            }
            i += 1;
        }
        limit
    }

    fn is_maybe_or_void_type(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        if self.is_punct(start, "?") {
            return true;
        }
        let mut depth = 0usize;
        let mut k = start;
        while k < end {
            if depth == 0 && (self.is_ident(k, "void") || self.is_ident(k, "undefined")) {
                let left_ok = k == start || self.is_punct(k - 1, "|");
                let right_ok = k + 1 == end || self.is_punct(k + 1, "|");
                if left_ok && right_ok {
                    return true;
                }
            }
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.is_punct(k, "<") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.is_punct(k, ">") || self.kind(k) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            }
            k += 1;
        }
        false
    }

    fn rewrite_return_type(&mut self, colon: usize, limit: usize, strip_return: bool) -> usize {
        let mut k = colon + 1;
        if k >= limit {
            return limit;
        }
        // `: %checks` (no return type before `%checks`)
        if self.kind(k) == Some(TokKind::PercentChecks) {
            let end = self.skip_percent_checks(k, limit);
            self.edit(self.toks[colon].start, self.toks[end - 1].end, " ");
            return end;
        }
        // `: implies x is T` -> `: x is T`
        if self.is_ident(k, "implies") && k + 2 < limit && self.is_ident(k + 2, "is") {
            self.erase_tok(k);
            k += 1;
        }
        // `: asserts x is T` / `: x is T`
        if k + 1 < limit && self.is_ident(k, "asserts") && self.kind(k + 1) == Some(TokKind::Ident) {
            k += 2;
            if k < limit && self.is_ident(k, "is") {
                k += 1;
                let end = self.rewrite_type(k, limit, false);
                if strip_return {
                    self.edit(self.toks[colon].start, self.toks[end - 1].end, " ");
                }
                return end;
            }
            if strip_return {
                self.edit(self.toks[colon].start, self.toks[k - 1].end, " ");
            }
            return k;
        }
        if k + 1 < limit && self.kind(k) == Some(TokKind::Ident) && self.is_ident(k + 1, "is") {
            k += 2;
            let end = self.rewrite_type(k, limit, false);
            if strip_return {
                self.edit(self.toks[colon].start, self.toks[end - 1].end, " ");
            }
            return end;
        }
        let mut end = self.rewrite_type(k, limit, true);
        if end < limit && self.kind(end) == Some(TokKind::PercentChecks) {
            end = self.erase_percent_checks(end, limit);
        }
        if strip_return && end > colon {
            self.edit(self.toks[colon].start, self.toks[end - 1].end, " ");
        }
        end
    }

    fn skip_percent_checks(&self, i: usize, limit: usize) -> usize {
        if i + 1 < limit && self.is_punct(i + 1, "(") {
            return (self.find_matching(i + 1, limit, "(", ")") + 1).min(limit);
        }
        i + 1
    }

    fn erase_percent_checks(&mut self, i: usize, limit: usize) -> usize {
        let end = self.skip_percent_checks(i, limit);
        self.edit(self.toks[i].start, self.toks[end - 1].end, " ".repeat(self.toks[end - 1].end - self.toks[i].start));
        end
    }

    fn skip_renders(&self, i: usize, limit: usize) -> usize {
        let mut k = i + 1;
        if k < limit && (self.is_punct(k, "?") || self.is_punct(k, "*")) {
            k += 1;
        }
        // Consume the rendered type expression
        if k < limit {
            self.skip_type_expr(k, limit)
        } else {
            limit
        }
    }

    fn rewrite_class(&mut self, i: usize, limit: usize, ambient: bool) -> usize {
        let mut k = i + 1;
        if k < limit && self.kind(k) == Some(TokKind::Ident) && !matches!(self.text(k), "extends" | "implements" | "mixins") {
            k += 1;
        }
        if k < limit && self.is_punct(k, "<") {
            k = self.rewrite_type_params(k, limit, false);
        }
        let mut has_extends = false;
        while k < limit && !self.is_punct(k, "{") {
            if self.is_ident(k, "extends") {
                has_extends = true;
                k += 1;
            } else if self.is_ident(k, "mixins") {
                self.replace_tok(k, if has_extends { "implements" } else { "extends" });
                has_extends = true;
                k += 1;
            } else if self.is_punct(k, "<") {
                k = self.rewrite_type_args(k);
            } else if self.is_punct(k, "(") {
                let c = self.find_matching(k, limit, "(", ")");
                self.rewrite_range(k + 1, c, false);
                k = c + 1;
            } else {
                k += 1;
            }
        }
        if k >= limit || !self.is_punct(k, "{") {
            return k;
        }
        let close = self.find_matching(k, limit, "{", "}");
        self.rewrite_class_body(k + 1, close, ambient);
        (close + 1).min(limit)
    }

    fn rewrite_class_body(&mut self, mut i: usize, end: usize, _ambient: bool) {
        while i < end {
            if self.is_punct(i, ";") {
                i += 1;
                continue;
            }
            // Modifiers: `static`, `async`, `declare`, `public`, `private`, `protected`, `readonly`, `override`
            while i < end && self.kind(i) == Some(TokKind::Ident) && matches!(self.text(i), "static" | "async" | "declare" | "public" | "private" | "protected" | "readonly" | "override" | "abstract") {
                // `static { ... }` block
                if self.is_ident(i, "static") && i + 1 < end && self.is_punct(i + 1, "{") {
                    let close = self.find_matching(i + 1, end, "{", "}");
                    self.rewrite_range(i + 2, close, false);
                    i = close + 1;
                    break;
                }
                // Make sure modifier isn't actually the member name itself (`static() {}`, `static: number;`)
                if i + 1 < end && (self.is_punct(i + 1, "(") || self.is_punct(i + 1, ":") || self.is_punct(i + 1, "=") || self.is_punct(i + 1, ";") || self.is_punct(i + 1, "<")) {
                    break;
                }
                i += 1;
            }
            if i >= end {
                break;
            }
            // Variance `+` / `-` on class field or indexer
            if self.is_punct(i, "+") {
                self.replace_tok(i, "readonly ");
                i += 1;
            } else if self.is_punct(i, "-") {
                self.erase_tok(i);
                i += 1;
            }
            if i >= end {
                break;
            }
            // Indexer `[key: string]: T` or `[string]: T`
            if self.is_punct(i, "[") {
                let close = self.find_matching(i, end, "[", "]");
                if close + 1 < end && self.is_punct(close + 1, ":") {
                    self.rewrite_indexer(i, close);
                    i = self.rewrite_type(close + 2, end, false);
                    continue;
                }
                // Computed method or property `[expr](...)` or `[expr]: Type`
                self.rewrite_range(i + 1, close, false);
                i = close + 1;
            } else {
                // `get` / `set` accessor
                let mut is_setter = false;
                if (self.is_ident(i, "get") || self.is_ident(i, "set"))
                    && i + 1 < end
                    && !self.is_punct(i + 1, "(")
                    && !self.is_punct(i + 1, ":")
                    && !self.is_punct(i + 1, "=")
                    && !self.is_punct(i + 1, ";")
                {
                    is_setter = self.is_ident(i, "set");
                    i += 1;
                }
                if self.is_punct(i, "*") {
                    i += 1;
                }
                if i >= end {
                    break;
                }
                let is_ctor = self.is_ident(i, "constructor");
                if self.is_punct(i, "[") {
                    let close = self.find_matching(i, end, "[", "]");
                    self.rewrite_range(i + 1, close, false);
                    i = close + 1;
                } else if self.is_punct(i, "#") && i + 1 < end {
                    i += 2;
                } else if !self.is_punct(i, "(") {
                    i += 1;
                }
                // Method or callable signature: `[<T>](...): R [{ ... }]`
                if i < end && (self.is_punct(i, "<") || self.is_punct(i, "(")) {
                    if self.is_punct(i, "<") {
                        i = self.rewrite_type_params(i, end, false);
                    }
                    if i < end && self.is_punct(i, "(") {
                        i = self.rewrite_value_params(i, end);
                    }
                    if i < end && self.is_punct(i, ":") {
                        i = self.rewrite_return_type(i, end, is_ctor || is_setter);
                    }
                    if i < end && self.kind(i) == Some(TokKind::PercentChecks) {
                        i = self.erase_percent_checks(i, end);
                    }
                    if i < end && self.is_punct(i, "{") {
                        let body_close = self.find_matching(i, end, "{", "}");
                        self.rewrite_range(i + 1, body_close, false);
                        i = body_close + 1;
                    }
                    continue;
                }
            }
            // Field: `[?]: Type [= init];`
            if i < end && self.is_punct(i, "?") {
                i += 1;
            }
            if i < end && self.is_punct(i, ":") {
                i = self.rewrite_type(i + 1, end, false);
            }
            if i < end && self.is_punct(i, "=") {
                i += 1;
                let init_end = self.find_class_field_end(i, end);
                self.rewrite_range(i, init_end, false);
                i = init_end;
            }
        }
    }

    fn find_class_field_end(&self, start: usize, end: usize) -> usize {
        let mut k = start;
        let mut depth = 0usize;
        while k < end {
            if depth == 0 && self.is_punct(k, ";") {
                return k;
            }
            if depth == 0 && k > start && self.line_before(k) && !self.is_punct(k, ".") && !self.is_punct(k, "?.") && !self.is_punct(k, "?") && !self.is_punct(k, ":") && !self.is_punct(k, "|") && !self.is_punct(k, "&") && !self.is_punct(k, "+") && !self.is_punct(k, "-") {
                return k;
            }
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.kind(k) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            }
            k += 1;
        }
        end
    }

    fn rewrite_brace_block(&mut self, open: usize, limit: usize, in_ambient: bool) -> usize {
        let close = self.find_matching(open, limit, "{", "}");
        // Scan inside `{ ... }` — may be a statement block or an object literal (including methods with Flow types).
        let mut i = open + 1;
        while i < close {
            // Object literal method: `[async] [get|set] [*] name[<T>](params): Ret { ... }`
            if (self.is_ident(i, "get") || self.is_ident(i, "set"))
                && i + 2 < close
                && self.kind(i + 1) == Some(TokKind::Ident)
                && self.is_punct(i + 2, "(")
            {
                let is_setter = self.is_ident(i, "set");
                let after = self.rewrite_value_params(i + 2, close);
                let after = if after < close && self.is_punct(after, ":") {
                    self.rewrite_return_type(after, close, is_setter)
                } else {
                    after
                };
                if after < close && self.is_punct(after, "{") {
                    let b_close = self.find_matching(after, close, "{", "}");
                    self.rewrite_range(after + 1, b_close, false);
                    i = b_close + 1;
                    continue;
                }
                i = after;
                continue;
            }
            // Regular object method: `foo(a: ?string): number { ... }`
            if self.kind(i) == Some(TokKind::Ident)
                && !matches!(self.text(i), "if" | "while" | "for" | "switch" | "catch" | "with" | "function" | "return")
                && i + 1 < close
                && (self.is_punct(i + 1, "(") || (self.is_punct(i + 1, "<") && self.is_method_head(i + 1, close)))
                && (i == open + 1 || self.is_punct(i - 1, ",") || self.is_ident(i - 1, "async") || self.is_punct(i - 1, "*"))
            {
                let mut k = i + 1;
                if self.is_punct(k, "<") {
                    k = self.skip_angles(k, close);
                }
                if k < close && self.is_punct(k, "(") {
                    let p_close = self.find_matching(k, close, "(", ")");
                    let mut after = p_close + 1;
                    if after < close && self.is_punct(after, ":") {
                        after = self.skip_type_expr(after + 1, close);
                    }
                    if after < close && self.is_punct(after, "{") {
                        let mut p = i + 1;
                        if self.is_punct(p, "<") {
                            p = self.rewrite_type_params(p, close, false);
                        }
                        p = self.rewrite_value_params(p, close);
                        if p < close && self.is_punct(p, ":") {
                            p = self.rewrite_return_type(p, close, false);
                        }
                        if p < close && self.is_punct(p, "{") {
                            let b_close = self.find_matching(p, close, "{", "}");
                            self.rewrite_range(p + 1, b_close, false);
                            i = b_close + 1;
                            continue;
                        }
                    }
                }
            }
            let next = self.rewrite_item(i, close, in_ambient);
            i = next.max(i + 1);
        }
        (close + 1).min(limit)
    }

    fn is_method_head(&self, lt: usize, limit: usize) -> bool {
        let after = self.skip_angles(lt, limit);
        after < limit && self.is_punct(after, "(")
    }

    // -- Arrows, Parenthesized Casts, Call Type Args -------------------------

    fn is_generic_arrow_at(&self, lt: usize, limit: usize) -> bool {
        let prev = lt.checked_sub(1).and_then(|p| self.toks.get(p).copied());
        if !prev_allows_expr(self.src, prev) && !prev.is_some_and(|p| p.kind == TokKind::Ident && p.text(self.src) == "async") {
            return false;
        }
        let after = self.skip_angles(lt, limit);
        if after >= limit || !self.is_punct(after, "(") {
            return false;
        }
        self.is_arrow_paren(after, limit)
    }

    fn rewrite_generic_arrow(&mut self, lt: usize, limit: usize) -> usize {
        let after = self.rewrite_type_params(lt, limit, true);
        if after < limit && self.is_punct(after, "(") {
            return self.rewrite_arrow(after, limit);
        }
        after
    }

    fn is_arrow_paren(&self, open: usize, limit: usize) -> bool {
        let close = self.find_matching(open, limit, "(", ")");
        let k = close + 1;
        if k >= limit {
            return false;
        }
        if self.is_punct(k, "=>") {
            return true;
        }
        if self.is_punct(k, ":") {
            let after_ret = self.skip_return_for_arrow(k + 1, limit);
            return after_ret < limit && self.is_punct(after_ret, "=>");
        }
        false
    }

    fn skip_return_for_arrow(&self, mut i: usize, limit: usize) -> usize {
        let mut depth = 0usize;
        while i < limit {
            if depth == 0 && self.is_punct(i, "=>") {
                return i;
            }
            if depth == 0 && (self.is_punct(i, ";") || self.is_punct(i, ",")) {
                return limit;
            }
            if self.is_punct(i, "(") || self.is_punct(i, "[") || self.is_punct(i, "{") || self.is_punct(i, "<") || self.kind(i) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(i, ")") || self.is_punct(i, "]") || self.is_punct(i, "}") || self.is_punct(i, ">") || self.kind(i) == Some(TokKind::ExactClose) {
                if depth == 0 {
                    return limit;
                }
                depth -= 1;
            }
            i += 1;
        }
        limit
    }

    fn rewrite_arrow(&mut self, open: usize, limit: usize) -> usize {
        let mut k = self.rewrite_value_params(open, limit);
        if k < limit && self.is_punct(k, ":") {
            // Rewrite return type up to `=>`
            let arrow = self.skip_return_for_arrow(k + 1, limit);
            if arrow < limit {
                self.rewrite_return_type(k, arrow, false);
                k = arrow;
            }
        }
        if k < limit && self.is_punct(k, "=>") {
            return k + 1;
        }
        k
    }

    fn rewrite_paren(&mut self, open: usize, limit: usize) -> usize {
        if self.is_arrow_paren(open, limit) {
            return self.rewrite_arrow(open, limit);
        }
        let close = self.find_matching(open, limit, "(", ")");
        // Check for a Flow type cast `(expr: Type)` at depth 0 inside `(...)` with ternary depth 0.
        // Note: a `(` directly following `if`/`while`/`switch`/`for`/`with` or a callee `foo(...)` is NOT a type cast!
        let prev = open.checked_sub(1);
        let is_call_or_ctrl = prev.is_some_and(|p| {
            let t = self.toks[p];
            match t.kind {
                TokKind::Ident => !matches!(t.text(self.src), "return" | "throw" | "case" | "typeof" | "void" | "delete" | "yield" | "await" | "in" | "instanceof" | "of" | "new" | "else" | "do" | "default"),
                TokKind::Punct => matches!(t.text(self.src), ")" | "]" | ">" | "?."),
                _ => false,
            }
        });
        if !is_call_or_ctrl {
            let mut k = open + 1;
            let mut depth = 0usize;
            let mut ternary = 0usize;
            let mut cast_colon = None;
            while k < close {
                if depth == 0 {
                    if self.is_punct(k, "?") {
                        ternary += 1;
                    } else if self.is_punct(k, ":") {
                        if ternary > 0 {
                            ternary -= 1;
                        } else {
                            cast_colon = Some(k);
                            break;
                        }
                    } else if self.is_punct(k, ";") {
                        break;
                    }
                }
                if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.kind(k) == Some(TokKind::ExactOpen) {
                    depth += 1;
                } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.kind(k) == Some(TokKind::ExactClose) {
                    depth = depth.saturating_sub(1);
                }
                k += 1;
            }
            if let Some(colon) = cast_colon {
                // Rewrite LHS expression first, replace `:` with ` as `, then rewrite RHS Flow type!
                self.rewrite_range(open + 1, colon, false);
                self.replace_tok(colon, " as ");
                self.rewrite_type(colon + 1, close, false);
                return (close + 1).min(limit);
            }
        }
        self.rewrite_range(open + 1, close, false);
        (close + 1).min(limit)
    }

    fn is_call_type_args(&self, lt: usize, limit: usize) -> bool {
        let Some(prev) = lt.checked_sub(1) else { return false };
        let prev_ok = self.kind(prev) == Some(TokKind::Ident)
            && !matches!(self.text(prev), "return" | "throw" | "case" | "yield" | "await" | "in" | "instanceof" | "of")
            || self.is_punct(prev, "]")
            || self.is_punct(prev, ")");
        if !prev_ok {
            return false;
        }
        let after = self.skip_angles(lt, limit);
        if after >= limit || after <= lt + 1 {
            return false;
        }
        // Only treat `<...>` as explicit call type arguments when immediately followed by `(` or template.
        // Also disallow expression-only operators (`&&`, `||`, `;`, `===`, `!==`) at top level inside `<...>`.
        let next_is_call = self.is_punct(after, "(") || self.kind(after) == Some(TokKind::Template);
        if !next_is_call {
            return false;
        }
        let mut depth = 0usize;
        for k in lt + 1..after - 1 {
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.is_punct(k, "<") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.is_punct(k, ">") || self.kind(k) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            } else if depth == 0 && self.kind(k) == Some(TokKind::Punct) && matches!(self.text(k), "&&" | "||" | ";" | "===" | "!==" | "==" | "!=" | "<=" | ">=") {
                return false;
            }
        }
        true
    }

    // -- Type Parameters `<+T: Bound = Default>` & Type Arguments `<A, B>` ---

    fn rewrite_type_params(&mut self, lt: usize, limit: usize, tsx_arrow: bool) -> usize {
        let after = self.skip_angles(lt, limit);
        let gt = after.saturating_sub(1);
        if gt <= lt || !self.is_punct(gt, ">") {
            return lt + 1;
        }
        let mut count = 0usize;
        let mut has_constraint_or_default = false;
        let mut m = lt + 1;
        while m < gt {
            let p_end = self.find_comma(m, gt);
            if m < p_end {
                count += 1;
                let mut p = m;
                if self.is_punct(p, "+") || self.is_punct(p, "-") {
                    self.erase_tok(p);
                    p += 1;
                }
                if p < p_end && self.is_ident(p, "const") {
                    p += 1;
                }
                if p < p_end && self.kind(p) == Some(TokKind::Ident) {
                    p += 1;
                }
                if p < p_end && self.is_punct(p, ":") {
                    has_constraint_or_default = true;
                    self.replace_tok(p, " extends ");
                    p = self.rewrite_type(p + 1, p_end, false);
                } else if p < p_end && self.is_ident(p, "extends") {
                    has_constraint_or_default = true;
                    p = self.rewrite_type(p + 1, p_end, false);
                }
                if p < p_end && self.is_punct(p, "=") {
                    has_constraint_or_default = true;
                    self.rewrite_type(p + 1, p_end, false);
                }
            }
            m = p_end + 1;
        }
        // In TSX, `<T>(x: T) => x` is parsed as a JSX tag unless there is a trailing comma `<T,>`.
        if tsx_arrow && count == 1 && !has_constraint_or_default && !self.is_punct(gt - 1, ",") {
            let pos = self.toks[gt].start;
            self.edit(pos, pos, ",");
        }
        after
    }

    fn rewrite_type_args(&mut self, lt: usize) -> usize {
        let after = self.skip_angles(lt, self.len());
        let gt = after.saturating_sub(1);
        if gt <= lt || !self.is_punct(gt, ">") {
            return lt + 1;
        }
        let mut m = lt + 1;
        while m < gt {
            let arg_end = self.find_comma(m, gt);
            if m < arg_end {
                self.rewrite_type(m, arg_end, false);
            }
            m = arg_end + 1;
        }
        after
    }

    // -- Recursive-descent Flow Type Rewriter --------------------------------

    /// Rewrites a Flow type expression starting at `i`, returning the token index after the type.
    /// `in_return` preserves `void` as `void` (instead of `undefined`) for function return types.
    fn rewrite_type(&mut self, i: usize, limit: usize, in_return: bool) -> usize {
        self.rewrite_type_conditional(i, limit, in_return)
    }

    fn rewrite_type_conditional(&mut self, i: usize, limit: usize, in_return: bool) -> usize {
        let k = self.rewrite_type_union(i, limit, in_return);
        if k < limit && self.is_ident(k, "extends") {
            let check_end = self.rewrite_type_union(k + 1, limit, false);
            if check_end < limit && self.is_punct(check_end, "?") {
                let true_end = self.rewrite_type(check_end + 1, limit, false);
                if true_end < limit && self.is_punct(true_end, ":") {
                    return self.rewrite_type(true_end + 1, limit, false);
                }
                return true_end;
            }
            return check_end;
        }
        k
    }

    fn rewrite_type_union(&mut self, mut i: usize, limit: usize, in_return: bool) -> usize {
        // Optional leading `|` or `&`
        if i < limit && (self.is_punct(i, "|") || self.is_punct(i, "&")) {
            i += 1;
        }
        let mut multi = false;
        let first_start = i;
        // Peek if there is a `|` or `&` after the first member so `string | void` knows it's in a union.
        let mut k = self.rewrite_type_prefix(i, limit, in_return && !self.starts_union(i, limit));
        while k < limit && (self.is_punct(k, "|") || self.is_punct(k, "&")) {
            multi = true;
            k += 1;
            k = self.rewrite_type_prefix(k, limit, false);
        }
        let _ = (multi, first_start);
        k
    }

    fn starts_union(&self, i: usize, limit: usize) -> bool {
        let after = self.skip_type_prefix(i, limit);
        after < limit && (self.is_punct(after, "|") || self.is_punct(after, "&"))
    }

    fn rewrite_type_prefix(&mut self, i: usize, limit: usize, in_return: bool) -> usize {
        if i >= limit {
            return limit;
        }
        // Prefix maybe type: `?T` -> `(T | null | undefined)`
        if self.is_punct(i, "?") {
            let end = self.rewrite_type_prefix(i + 1, limit, false);
            if end > i + 1 {
                self.replace_tok(i, "(");
                let pos = self.toks[end - 1].end;
                self.edit(pos, pos, " | null | undefined)");
            }
            return end;
        }
        // Flow React render types: `renders Foo`, `renders? Foo`, `renders* Foo`
        if self.is_ident(i, "renders") {
            let end = self.skip_renders(i, limit);
            self.edit(self.toks[i].start, self.toks[end - 1].end, "any");
            return end;
        }
        // `typeof expr` / `typeof import('...')`
        if self.is_ident(i, "typeof") {
            let mut k = i + 1;
            if k < limit && self.is_ident(k, "import") && k + 1 < limit && self.is_punct(k + 1, "(") {
                k = self.find_matching(k + 1, limit, "(", ")") + 1;
            } else {
                while k < limit && (self.kind(k) == Some(TokKind::Ident) || self.is_punct(k, ".") || self.is_punct(k, "<")) {
                    if self.is_punct(k, "<") {
                        k = self.rewrite_type_args(k);
                    } else {
                        k += 1;
                    }
                }
            }
            return self.rewrite_type_postfix(k, limit);
        }
        // `keyof T` / `readonly T`
        if (self.is_ident(i, "keyof") || self.is_ident(i, "readonly")) && i + 1 < limit {
            return self.rewrite_type_prefix(i + 1, limit, false);
        }
        // Generic function type `<T>(...) => R`
        if self.is_punct(i, "<") {
            let after_tp = self.rewrite_type_params(i, limit, false);
            if after_tp < limit && self.is_punct(after_tp, "(") {
                return self.rewrite_fn_type(after_tp, limit);
            }
            return after_tp;
        }
        // Function type `(...) => R` OR parenthesized type `(T)`
        if self.is_punct(i, "(") {
            let close = self.find_matching(i, limit, "(", ")");
            if close + 1 < limit && self.is_punct(close + 1, "=>") {
                return self.rewrite_fn_type(i, limit);
            }
            self.rewrite_type(i + 1, close, false);
            return self.rewrite_type_postfix((close + 1).min(limit), limit);
        }
        let end = self.rewrite_type_primary(i, limit, in_return);
        self.rewrite_type_postfix(end, limit)
    }

    fn rewrite_fn_type(&mut self, open: usize, limit: usize) -> usize {
        let close = self.find_matching(open, limit, "(", ")");
        let mut idx = 0usize;
        let mut m = open + 1;
        while m < close {
            let p_end = self.find_comma(m, close);
            if m < p_end {
                if self.is_punct(m, "...") {
                    // `...ident: Type` vs unnamed `...Type`
                    let named = m + 2 < p_end && self.kind(m + 1) == Some(TokKind::Ident) && (self.is_punct(m + 2, ":") || (m + 3 < p_end && self.is_punct(m + 2, "?") && self.is_punct(m + 3, ":")));
                    if named {
                        let colon = if self.is_punct(m + 2, ":") { m + 2 } else { m + 3 };
                        self.rewrite_type(colon + 1, p_end, false);
                    } else if m + 1 < p_end {
                        let pos = self.toks[m + 1].start;
                        self.edit(pos, pos, format!("_{idx}: "));
                        self.rewrite_type(m + 1, p_end, false);
                    }
                } else {
                    // Check if named: `ident: Type` or `ident?: Type`
                    let is_named = self.kind(m) == Some(TokKind::Ident)
                        && ((m + 1 < p_end && self.is_punct(m + 1, ":"))
                            || (m + 2 < p_end && self.is_punct(m + 1, "?") && self.is_punct(m + 2, ":")));
                    if is_named {
                        let colon = if self.is_punct(m + 1, ":") { m + 1 } else { m + 2 };
                        self.rewrite_type(colon + 1, p_end, false);
                    } else {
                        // Unnamed Flow parameter: e.g. `string`, `?number`, `string?`, `?: string`
                        if self.is_punct(m, "?") && m + 1 < p_end && self.is_punct(m + 1, ":") {
                            let pos = self.toks[m].start;
                            self.edit(pos, pos, format!("_{idx}"));
                            self.rewrite_type(m + 2, p_end, false);
                        } else if p_end >= m + 2 && self.is_punct(p_end - 1, "?") {
                            let pos = self.toks[m].start;
                            self.edit(pos, pos, format!("_{idx}?: "));
                            self.erase_tok(p_end - 1);
                            self.rewrite_type(m, p_end - 1, false);
                        } else {
                            let pos = self.toks[m].start;
                            self.edit(pos, pos, format!("_{idx}: "));
                            self.rewrite_type(m, p_end, false);
                        }
                    }
                }
                idx += 1;
            }
            m = p_end + 1;
        }
        let mut after = close + 1;
        if after < limit && self.is_punct(after, "=>") {
            after = self.rewrite_type(after + 1, limit, true);
        }
        after
    }

    fn rewrite_type_primary(&mut self, i: usize, limit: usize, in_return: bool) -> usize {
        if i >= limit {
            return limit;
        }
        // Exact `{| ... |}` or regular `{ ... }` object type
        if self.kind(i) == Some(TokKind::ExactOpen) || self.is_punct(i, "{") {
            return self.rewrite_object_type(i, limit, self.kind(i) == Some(TokKind::ExactOpen));
        }
        // Tuple type `[A, +b?: B, ...C]`
        if self.is_punct(i, "[") {
            let close = self.find_matching(i, limit, "[", "]");
            let mut m = i + 1;
            while m < close {
                let e_end = self.find_comma(m, close);
                if m < e_end {
                    let mut p = m;
                    if self.is_punct(p, "+") || self.is_punct(p, "-") {
                        self.erase_tok(p);
                        p += 1;
                    }
                    if self.is_punct(p, "...") {
                        p += 1;
                    }
                    // Labeled tuple element: `name: Type` or `name?: Type`
                    if p + 1 < e_end && self.kind(p) == Some(TokKind::Ident) && self.is_punct(p + 1, ":") {
                        self.rewrite_type(p + 2, e_end, false);
                    } else if p + 2 < e_end && self.kind(p) == Some(TokKind::Ident) && self.is_punct(p + 1, "?") && self.is_punct(p + 2, ":") {
                        self.rewrite_type(p + 3, e_end, false);
                    } else {
                        self.rewrite_type(p, e_end, false);
                    }
                }
                m = e_end + 1;
            }
            return (close + 1).min(limit);
        }
        // Flow existential type `*` -> `any`
        if self.is_punct(i, "*") {
            self.replace_tok(i, "any");
            return i + 1;
        }
        // Negative numeric literal type `-1`
        if (self.is_punct(i, "-") || self.is_punct(i, "+")) && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Number) {
            return i + 2;
        }
        // Literal types (`'a'`, `123`, `` `tpl` ``)
        if matches!(self.kind(i), Some(TokKind::String | TokKind::Number | TokKind::Template)) {
            return i + 1;
        }
        // Identifier / qualified type name `A.B<T, U>`
        if self.kind(i) == Some(TokKind::Ident) {
            let name = self.text(i);
            let mut k = i + 1;
            let qualified = k < limit && self.is_punct(k, ".");
            if !qualified {
                match name {
                    "mixed" => self.replace_tok(i, "unknown"),
                    "empty" => self.replace_tok(i, "never"),
                    "Object" => self.replace_tok(i, if self.mode == Mode::ToTypeScript { "Record<string, any>" } else { "any" }),
                    "Function" => self.replace_tok(i, "(...args: any[]) => any"),
                    "void" if !in_return => self.replace_tok(i, "undefined"),
                    _ => {}
                }
                // In ToTypeScript mode, rewrite Flow utility types to idiomatic TypeScript equivalents!
                if self.mode == Mode::ToTypeScript
                    && let Some(next) = self.rewrite_utility_for_ts(i, limit)
                {
                    return next;
                }
            } else {
                // Qualified name: handle `React.Node`, `React.MixedElement`, `React.Element<T>`, etc.
                if name == "React"
                    && k + 1 < limit
                    && self.kind(k + 1) == Some(TokKind::Ident)
                    && let Some(next) = self.rewrite_react_flow_type(i, k + 1, limit)
                {
                    return next;
                }
                while k < limit && self.is_punct(k, ".") && k + 1 < limit && self.kind(k + 1) == Some(TokKind::Ident) {
                    k += 2;
                }
            }
            if k < limit && self.is_punct(k, "<") {
                // Keep `Promise<void>` as `void` inside the single type arg of `Promise`!
                if name == "Promise" && !qualified && k + 2 < limit && self.is_ident(k + 1, "void") && self.is_punct(k + 2, ">") {
                    return k + 3;
                }
                k = self.rewrite_type_args(k);
            }
            return k;
        }
        i + 1
    }

    fn rewrite_react_flow_type(&mut self, react_i: usize, member_i: usize, limit: usize) -> Option<usize> {
        let member = self.text(member_i);
        match member {
            "Node" => {
                self.replace_tok(member_i, "ReactNode");
                Some(member_i + 1)
            }
            "MixedElement" => {
                self.edit(self.toks[react_i].start, self.toks[member_i].end, "React.ReactElement<any>");
                Some(member_i + 1)
            }
            "StatelessFunctionalComponent" => {
                self.replace_tok(member_i, "FC");
                let mut k = member_i + 1;
                if k < limit && self.is_punct(k, "<") {
                    k = self.rewrite_type_args(k);
                }
                Some(k)
            }
            "AbstractComponent" => {
                // `React.AbstractComponent<Config, Instance>` -> `React.ComponentType<Config>`
                if member_i + 1 < limit && self.is_punct(member_i + 1, "<") {
                    let lt = member_i + 1;
                    let after = self.skip_angles(lt, limit);
                    let gt = after.saturating_sub(1);
                    let first_end = self.find_comma(lt + 1, gt);
                    if first_end > lt + 1 {
                        self.rewrite_type(lt + 1, first_end, false);
                        let cfg = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        self.edit(self.toks[react_i].start, self.toks[gt].end, format!("React.ComponentType<{cfg}>"));
                        return Some(after);
                    }
                }
                None
            }
            "Element" => {
                // `React.Element<typeof Foo>` -> `React.ReactElement<any>` (TS ReactElement takes props, not component type)
                if member_i + 1 < limit && self.is_punct(member_i + 1, "<") {
                    let lt = member_i + 1;
                    let after = self.skip_angles(lt, limit);
                    let gt = after.saturating_sub(1);
                    self.edit(self.toks[react_i].start, self.toks[gt].end, "React.ReactElement<any>");
                    return Some(after);
                }
                None
            }
            "ChildrenArray" => {
                if member_i + 1 < limit && self.is_punct(member_i + 1, "<") {
                    let lt = member_i + 1;
                    let after = self.skip_angles(lt, limit);
                    let gt = after.saturating_sub(1);
                    if gt > lt + 1 {
                        self.rewrite_type(lt + 1, gt, false);
                        let inner = render_slice(self.src, self.toks[lt + 1].start..self.toks[gt - 1].end, &self.edits);
                        self.edit(self.toks[react_i].start, self.toks[gt].end, format!("({inner} | ReadonlyArray<{inner}>)"));
                        return Some(after);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn rewrite_utility_for_ts(&mut self, i: usize, limit: usize) -> Option<usize> {
        let name = self.text(i);
        // Simple 1:1 renames
        let direct = match name {
            "$ReadOnly" => Some("Readonly"),
            "$ReadOnlyArray" => Some("ReadonlyArray"),
            "$ReadOnlyMap" => Some("ReadonlyMap"),
            "$ReadOnlySet" => Some("ReadonlySet"),
            "$Shape" => Some("Partial"),
            "$NonMaybeType" => Some("NonNullable"),
            "$FlowFixMe" | "$FlowIssue" | "$FlowExpectedError" | "$FlowIgnore" => {
                self.replace_tok(i, "any");
                return Some(i + 1);
            }
            "React$Node" => {
                self.replace_tok(i, "React.ReactNode");
                return Some(i + 1);
            }
            _ => None,
        };
        if let Some(ts_name) = direct {
            self.replace_tok(i, ts_name);
            let mut k = i + 1;
            if k < limit && self.is_punct(k, "<") {
                k = self.rewrite_type_args(k);
            }
            return Some(k);
        }
        // Unary / binary structural rewrites
        if i + 1 < limit && self.is_punct(i + 1, "<") {
            let lt = i + 1;
            let after = self.skip_angles(lt, limit);
            let gt = after.saturating_sub(1);
            if gt > lt + 1 {
                let first_end = self.find_comma(lt + 1, gt);
                match name {
                    "$Exact" | "Exact" | "$Subtype" | "$Abstract" => {
                        self.rewrite_type(lt + 1, first_end, false);
                        let a = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        self.edit(self.toks[i].start, self.toks[gt].end, a);
                        return Some(after);
                    }
                    "$Keys" | "Keys" => {
                        self.rewrite_type(lt + 1, first_end, false);
                        let a = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        self.edit(self.toks[i].start, self.toks[gt].end, format!("keyof {a}"));
                        return Some(after);
                    }
                    "$Values" | "Values" => {
                        self.rewrite_type(lt + 1, first_end, false);
                        let a = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        self.edit(self.toks[i].start, self.toks[gt].end, format!("{a}[keyof {a}]"));
                        return Some(after);
                    }
                    "$PropertyType" | "$ElementType" if first_end < gt => {
                        self.rewrite_type(lt + 1, first_end, false);
                        self.rewrite_type(first_end + 1, gt, false);
                        let a = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        let b = render_slice(self.src, self.toks[first_end + 1].start..self.toks[gt - 1].end, &self.edits);
                        self.edit(self.toks[i].start, self.toks[gt].end, format!("{a}[{b}]"));
                        return Some(after);
                    }
                    "Class" => {
                        self.rewrite_type(lt + 1, first_end, false);
                        let a = render_slice(self.src, self.toks[lt + 1].start..self.toks[first_end - 1].end, &self.edits);
                        self.edit(self.toks[i].start, self.toks[gt].end, format!("(abstract new (...args: any[]) => {a})"));
                        return Some(after);
                    }
                    "$Diff" | "$Rest" | "$ObjMap" | "$ObjMapi" | "$TupleMap" | "$Call" | "$Exports" => {
                        self.remaining.push(name.to_owned());
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn rewrite_type_postfix(&mut self, mut i: usize, limit: usize) -> usize {
        while i < limit {
            // `T[]` or `T[K]`
            if self.is_punct(i, "[") {
                let close = self.find_matching(i, limit, "[", "]");
                if close > i + 1 {
                    self.rewrite_type(i + 1, close, false);
                }
                i = (close + 1).min(limit);
                continue;
            }
            // Optional indexed access `T?.['k']`
            if self.is_punct(i, "?.") && i + 1 < limit && self.is_punct(i + 1, "[") {
                let close = self.find_matching(i + 1, limit, "[", "]");
                self.replace_tok(i, "");
                if close > i + 2 {
                    self.rewrite_type(i + 2, close, false);
                }
                i = (close + 1).min(limit);
                continue;
            }
            break;
        }
        i
    }

    /// Rewrites an object or interface type body `{ ... }` or `{| ... |}`.
    /// Handles exact `{| |}`, inexact `, ...`, object type spreads `...A`, variance `+`/`-`,
    /// unnamed indexers `[string]: T`, internal slots `[[call]]`, methods, and setters.
    fn rewrite_object_type(&mut self, open: usize, limit: usize, exact: bool) -> usize {
        let close = if exact {
            self.find_matching_exact(open, limit)
        } else {
            self.find_matching(open, limit, "{", "}")
        };
        // First scan top-level entries to see if there are any object type spreads `...Type`!
        let entries = self.split_object_type_entries(open + 1, close);
        let has_spread = entries.iter().any(|&(s, e)| s + 1 < e && self.is_punct(s, "..."));

        if has_spread {
            // Rewrite every member in place, then assemble `(Spread1 & Spread2 & { own... })`.
            let mut spreads = Vec::new();
            let mut own = Vec::new();
            let mut inexact = false;
            for (s, e) in entries {
                if self.is_punct(s, "...") {
                    if s + 1 == e {
                        inexact = true;
                    } else {
                        let ty_end = self.rewrite_type(s + 1, e, false);
                        if ty_end > s + 1 {
                            spreads.push(render_slice(self.src, self.toks[s + 1].start..self.toks[ty_end - 1].end, &self.edits));
                        }
                    }
                } else {
                    self.rewrite_object_type_member(s, e);
                    own.push(render_slice(self.src, self.toks[s].start..self.toks[e - 1].end, &self.edits));
                }
            }
            let mut parts = spreads;
            if inexact {
                own.push("[__flow_inexact: string]: any".into());
            }
            if !own.is_empty() {
                parts.push(format!("{{ {} }}", own.join(", ")));
            }
            let replacement = if parts.is_empty() { "{}".into() } else { format!("({})", parts.join(" & ")) };
            self.edit(self.toks[open].start, self.toks[close].end, replacement);
            return (close + 1).min(limit);
        }

        // No spreads: edit minimally in place to preserve 1:1 offsets!
        if exact {
            self.replace_tok(open, "{ ");
            self.replace_tok(close, " }");
        }
        for (s, e) in entries {
            if self.is_punct(s, "...") && s + 1 == e {
                // Trailing inexact ellipsis `{ a: number, ... }`
                if self.mode == Mode::ToTypeScript {
                    self.edit(self.toks[s].start, self.toks[s].end, "[key: string]: any");
                } else {
                    self.edit(self.toks[s].start, self.toks[s].end, "[__flow_inexact: string]: any");
                }
            } else {
                self.rewrite_object_type_member(s, e);
            }
        }
        (close + 1).min(limit)
    }

    fn split_object_type_entries(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut cur = start;
        let mut k = start;
        let mut depth = 0usize;
        while k < end {
            if depth == 0 && (self.is_punct(k, ",") || self.is_punct(k, ";")) {
                if k > cur {
                    out.push((cur, k));
                }
                cur = k + 1;
                k += 1;
                continue;
            }
            if depth == 0 && k > cur && self.line_before(k) && self.starts_object_member(k, end) {
                // Only split on newline if previous token wasn't a continuation (`:`, `|`, `&`, `=>`, `?`, `+`, `-`, `...`)
                let prev = self.toks[k - 1];
                let cont = prev.kind == TokKind::Punct && matches!(prev.text(self.src), ":" | "|" | "&" | "=>" | "?" | "+" | "-" | "..." | ".");
                if !cont {
                    out.push((cur, k));
                    cur = k;
                }
            }
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.is_punct(k, "<") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.is_punct(k, ">") || self.kind(k) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            }
            k += 1;
        }
        if cur < end {
            out.push((cur, end));
        }
        out
    }

    fn starts_object_member(&self, i: usize, end: usize) -> bool {
        if self.is_punct(i, "...") || self.is_punct(i, "+") || self.is_punct(i, "-") || self.is_punct(i, "[") || self.is_punct(i, "(") {
            return true;
        }
        if matches!(self.kind(i), Some(TokKind::Ident | TokKind::String | TokKind::Number)) {
            if i + 1 < end && (self.is_punct(i + 1, ":") || self.is_punct(i + 1, "?") || self.is_punct(i + 1, "(") || self.is_punct(i + 1, "<")) {
                return true;
            }
            if matches!(self.text(i), "static" | "get" | "set" | "readonly") {
                return true;
            }
        }
        false
    }

    fn rewrite_object_type_member(&mut self, mut i: usize, end: usize) {
        if i >= end {
            return;
        }
        // Internal slot `[[call]]: ...` -> erase
        if self.is_punct(i, "[") && i + 1 < end && self.is_punct(i + 1, "[") {
            self.edit(self.toks[i].start, self.toks[end - 1].end, " ");
            return;
        }
        if self.is_ident(i, "static") && i + 1 < end && !self.is_punct(i + 1, ":") && !self.is_punct(i + 1, "(") {
            i += 1;
        }
        if self.is_punct(i, "+") {
            self.replace_tok(i, "readonly ");
            i += 1;
        } else if self.is_punct(i, "-") {
            self.erase_tok(i);
            i += 1;
        }
        if i >= end {
            return;
        }
        // Indexer `[key: string]: T` or `[string]: T`
        if self.is_punct(i, "[") {
            let close = self.find_matching(i, end, "[", "]");
            self.rewrite_indexer(i, close);
            if close + 1 < end && self.is_punct(close + 1, ":") {
                self.rewrite_type(close + 2, end, false);
            }
            return;
        }
        // Callable signature `(<T>)(params): Ret`
        if self.is_punct(i, "(") || self.is_punct(i, "<") {
            if self.is_punct(i, "<") {
                i = self.rewrite_type_params(i, end, false);
            }
            if i < end && self.is_punct(i, "(") {
                i = self.rewrite_callable_params(i, end);
            }
            if i < end && self.is_punct(i, ":") {
                self.rewrite_return_type(i, end, false);
            }
            return;
        }
        // Getter / setter
        let mut is_setter = false;
        if (self.is_ident(i, "get") || self.is_ident(i, "set"))
            && i + 1 < end
            && !self.is_punct(i + 1, ":")
            && !self.is_punct(i + 1, "?")
            && !self.is_punct(i + 1, "(")
        {
            is_setter = self.is_ident(i, "set");
            i += 1;
        }
        // Property or method name
        let is_ctor = self.is_ident(i, "constructor");
        i += 1;
        if i < end && self.is_punct(i, "?") {
            i += 1;
        }
        // Method `foo<T>(a: A): R`
        if i < end && (self.is_punct(i, "<") || self.is_punct(i, "(")) {
            if self.is_punct(i, "<") {
                i = self.rewrite_type_params(i, end, false);
            }
            if i < end && self.is_punct(i, "(") {
                i = self.rewrite_callable_params(i, end);
            }
            if i < end && self.is_punct(i, ":") {
                self.rewrite_return_type(i, end, is_ctor || is_setter);
            }
            return;
        }
        // Property `foo: Type`
        if i < end && self.is_punct(i, ":") {
            self.rewrite_type(i + 1, end, false);
        }
    }

    fn rewrite_callable_params(&mut self, open: usize, limit: usize) -> usize {
        let close = self.find_matching(open, limit, "(", ")");
        let mut idx = 0usize;
        let mut m = open + 1;
        while m < close {
            let p_end = self.find_comma(m, close);
            if m < p_end {
                if self.is_punct(m, "...") {
                    let named = m + 2 < p_end && self.kind(m + 1) == Some(TokKind::Ident) && self.is_punct(m + 2, ":");
                    if named {
                        self.rewrite_type(m + 3, p_end, false);
                    } else if m + 1 < p_end {
                        let pos = self.toks[m + 1].start;
                        self.edit(pos, pos, format!("_{idx}: "));
                        self.rewrite_type(m + 1, p_end, false);
                    }
                } else {
                    let is_named = self.kind(m) == Some(TokKind::Ident)
                        && ((m + 1 < p_end && self.is_punct(m + 1, ":"))
                            || (m + 2 < p_end && self.is_punct(m + 1, "?") && self.is_punct(m + 2, ":")));
                    if is_named {
                        let colon = if self.is_punct(m + 1, ":") { m + 1 } else { m + 2 };
                        self.rewrite_type(colon + 1, p_end, false);
                    } else {
                        let pos = self.toks[m].start;
                        self.edit(pos, pos, format!("_{idx}: "));
                        self.rewrite_type(m, p_end, false);
                    }
                }
                idx += 1;
            }
            m = p_end + 1;
        }
        (close + 1).min(limit)
    }

    fn rewrite_indexer(&mut self, open: usize, close: usize) {
        if open + 1 >= close {
            return;
        }
        // Named `[key: KeyType]` vs unnamed `[KeyType]`
        let named = open + 2 < close && self.kind(open + 1) == Some(TokKind::Ident) && self.is_punct(open + 2, ":");
        let ty_start = if named { open + 3 } else { open + 1 };
        if !named {
            let pos = self.toks[open + 1].start;
            self.edit(pos, pos, if self.mode == Mode::ToTypeScript { "key: " } else { "__key: " });
        }
        self.rewrite_type(ty_start, close, false);
        // TS index signatures only accept `string`, `number`, `symbol`, or template literal types.
        if matches!(self.mode, Mode::Engine { .. })
            && ty_start < close
            && !matches!(self.text(ty_start), "string" | "number" | "symbol")
            && self.kind(ty_start) != Some(TokKind::Template)
        {
            // Keep simple identifier alias (TS accepts `type K = string; { [k: K]: V }`),
            // fallback complex unions/literals to `string` to avoid TS1337.
            if !(ty_start + 1 == close && self.kind(ty_start) == Some(TokKind::Ident)) {
                self.edit(self.toks[ty_start].start, self.toks[close - 1].end, "string");
            }
        }
    }

    // -- Lookahead & Matching Helpers ----------------------------------------

    fn skip_type_expr(&self, mut i: usize, limit: usize) -> usize {
        if i < limit && (self.is_punct(i, "|") || self.is_punct(i, "&")) {
            i += 1;
        }
        let mut k = self.skip_type_prefix(i, limit);
        while k < limit && (self.is_punct(k, "|") || self.is_punct(k, "&")) {
            k = self.skip_type_prefix(k + 1, limit);
        }
        k
    }

    fn skip_type_prefix(&self, i: usize, limit: usize) -> usize {
        if i >= limit {
            return limit;
        }
        if self.is_punct(i, "?") || self.is_ident(i, "keyof") || self.is_ident(i, "readonly") {
            return self.skip_type_prefix(i + 1, limit);
        }
        if self.is_ident(i, "renders") {
            let mut k = i + 1;
            if k < limit && (self.is_punct(k, "?") || self.is_punct(k, "*")) {
                k += 1;
            }
            return self.skip_type_prefix(k, limit);
        }
        if self.is_ident(i, "typeof") {
            let mut k = i + 1;
            if k < limit && self.is_ident(k, "import") && k + 1 < limit && self.is_punct(k + 1, "(") {
                k = self.find_matching(k + 1, limit, "(", ")") + 1;
            } else {
                while k < limit && (self.kind(k) == Some(TokKind::Ident) || self.is_punct(k, ".")) {
                    k += 1;
                }
            }
            return self.skip_type_postfix(k, limit);
        }
        if self.is_punct(i, "<") {
            let after = self.skip_angles(i, limit);
            if after < limit && self.is_punct(after, "(") {
                let close = self.find_matching(after, limit, "(", ")");
                if close + 1 < limit && self.is_punct(close + 1, "=>") {
                    return self.skip_type_expr(close + 2, limit);
                }
            }
            return after;
        }
        if self.is_punct(i, "(") {
            let close = self.find_matching(i, limit, "(", ")");
            if close + 1 < limit && self.is_punct(close + 1, "=>") {
                return self.skip_type_expr(close + 2, limit);
            }
            return self.skip_type_postfix((close + 1).min(limit), limit);
        }
        let end = if self.kind(i) == Some(TokKind::ExactOpen) {
            (self.find_matching_exact(i, limit) + 1).min(limit)
        } else if self.is_punct(i, "{") {
            (self.find_matching(i, limit, "{", "}") + 1).min(limit)
        } else if self.is_punct(i, "[") {
            (self.find_matching(i, limit, "[", "]") + 1).min(limit)
        } else if self.kind(i) == Some(TokKind::Ident) {
            let mut k = i + 1;
            while k < limit && self.is_punct(k, ".") && k + 1 < limit && self.kind(k + 1) == Some(TokKind::Ident) {
                k += 2;
            }
            if k < limit && self.is_punct(k, "<") {
                k = self.skip_angles(k, limit);
            }
            k
        } else if (self.is_punct(i, "-") || self.is_punct(i, "+")) && i + 1 < limit && self.kind(i + 1) == Some(TokKind::Number) {
            i + 2
        } else {
            i + 1
        };
        self.skip_type_postfix(end, limit)
    }

    fn skip_type_postfix(&self, mut i: usize, limit: usize) -> usize {
        while i < limit {
            if self.is_punct(i, "[") {
                i = (self.find_matching(i, limit, "[", "]") + 1).min(limit);
            } else if self.is_punct(i, "?.") && i + 1 < limit && self.is_punct(i + 1, "[") {
                i = (self.find_matching(i + 1, limit, "[", "]") + 1).min(limit);
            } else {
                break;
            }
        }
        i
    }

    fn find_matching(&self, open: usize, limit: usize, l: &str, r: &str) -> usize {
        let mut depth = 0usize;
        for k in open..limit {
            if self.is_punct(k, l) {
                depth += 1;
            } else if self.is_punct(k, r) {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
        }
        limit.saturating_sub(1)
    }

    fn find_matching_exact(&self, open: usize, limit: usize) -> usize {
        let mut depth = 0usize;
        for k in open..limit {
            if self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.kind(k) == Some(TokKind::ExactClose) {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
        }
        limit.saturating_sub(1)
    }

    fn skip_angles(&self, lt: usize, limit: usize) -> usize {
        let mut depth = 0usize;
        let mut paren = 0usize;
        let mut brace = 0usize;
        let mut bracket = 0usize;
        for k in lt..limit {
            if self.is_punct(k, "(") {
                paren += 1;
            } else if self.is_punct(k, ")") {
                paren = paren.saturating_sub(1);
            } else if self.is_punct(k, "{") || self.kind(k) == Some(TokKind::ExactOpen) {
                brace += 1;
            } else if self.is_punct(k, "}") || self.kind(k) == Some(TokKind::ExactClose) {
                brace = brace.saturating_sub(1);
            } else if self.is_punct(k, "[") {
                bracket += 1;
            } else if self.is_punct(k, "]") {
                bracket = bracket.saturating_sub(1);
            } else if paren == 0 && brace == 0 && bracket == 0 {
                if self.is_punct(k, "<") {
                    depth += 1;
                } else if self.is_punct(k, ">") {
                    depth -= 1;
                    if depth == 0 {
                        return k + 1;
                    }
                } else if self.is_punct(k, ">>") {
                    if depth <= 2 {
                        return k + 1;
                    }
                    depth -= 2;
                } else if self.is_punct(k, ">>>") {
                    if depth <= 3 {
                        return k + 1;
                    }
                    depth -= 3;
                }
            }
        }
        lt + 1
    }

    fn find_comma(&self, start: usize, end: usize) -> usize {
        let mut depth = 0usize;
        for k in start..end {
            if depth == 0 && self.is_punct(k, ",") {
                return k;
            }
            if self.is_punct(k, "(") || self.is_punct(k, "[") || self.is_punct(k, "{") || self.is_punct(k, "<") || self.kind(k) == Some(TokKind::ExactOpen) {
                depth += 1;
            } else if self.is_punct(k, ")") || self.is_punct(k, "]") || self.is_punct(k, "}") || self.is_punct(k, ">") || self.kind(k) == Some(TokKind::ExactClose) {
                depth = depth.saturating_sub(1);
            }
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(src: &str) -> String {
        translate(src, Mode::ToTypeScript).text
    }

    fn engine_ts(src: &str) -> Translated {
        translate(src, Mode::Engine { include_prelude: false })
    }

    #[test]
    fn translates_core_flow_syntax() {
        assert_eq!(
            ts("// @flow strict\nexport type User = {| +name: string, age: ?number, -tag?: mixed |};\n"),
            "export type User = {  readonly name: string, age: (number | null | undefined),  tag?: unknown  };\n"
        );
        assert_eq!(
            ts("type Fn = (string, ?number, ...Array<boolean>) => empty;\n"),
            "type Fn = (_0: string, _1: (number | null | undefined), ..._2: Array<boolean>) => never;\n"
        );
        assert_eq!(
            ts("type Extended = {| ...Base, extra: ?string |};\n"),
            "type Extended = (Base & { extra: (string | null | undefined) });\n"
        );
        assert_eq!(
            ts("opaque type UserId: string = string;\nexport opaque type Token = number;\n"),
            "       type UserId = string;\nexport        type Token = number;\n"
        );
        assert_eq!(
            ts("function id<+T: { id: string }>(x: T): T { return (x: any); }\n"),
            "function id< T extends  { id: string }>(x: T): T { return (x as  any); }\n"
        );
        assert_eq!(
            ts("const arrow = <T>(x: T): T => x;\n"),
            "const arrow = <T,>(x: T): T => x;\n"
        );
        assert_eq!(
            ts("const a = cond ? 1 : (val: number);\n"),
            "const a = cond ? 1 : (val as  number);\n"
        );
    }

    #[test]
    fn translates_comment_types_declare_import_typeof_enum_and_component() {
        assert_eq!(
            ts("/*:: type P = {| x: number |}; */\nfunction f(p /*: P */) /*: ?number */ { return p.x; }\n"),
            "     type P = {  x: number  };   \nfunction f(p   : P   )   : (number | null | undefined)    { return p.x; }\n"
        );
        assert_eq!(
            ts("declare export function run(x: ?string): void;\ndeclare export opaque type Key: string;\n"),
            "export declare function run(x: (string | null | undefined)): void;\n        export        type Key = string;\n"
        );
        assert_eq!(
            ts("import typeof Foo from './foo';\n"),
            "import type { default as __flow_typeof_Foo } from './foo'; type Foo = typeof __flow_typeof_Foo;\n"
        );
        assert_eq!(
            ts("export enum Status of string { Ok = 'ok', Err = 'err', ... }\n"),
            "export enum Status  { Ok = 'ok', Err = 'err',     }\n"
        );
        assert_eq!(
            ts("export component Btn(label: string, onClick?: () => void) { return <button>{label}</button>; }\n"),
            "export function Btn({ label, onClick }: { label: string, onClick?: () => void }) { return <button>{label}</button>; }\n"
        );
    }

    #[test]
    fn span_map_round_trips_identifiers_after_length_changes() {
        let src = "// @flow\nexport function greet(a: ?string, user: User): string { return user.name; }\n";
        let tr = engine_ts(src);
        let orig_user = src.find("user: User").unwrap();
        let ts_user = tr.text.find("user: User").unwrap();
        assert_ne!(orig_user, ts_user, "?string expanded before user");
        assert_eq!(tr.map.orig_to_ts(orig_user), ts_user);
        assert_eq!(tr.map.ts_to_orig_start(ts_user), orig_user);
        assert_eq!(tr.map.ts_to_orig_end(ts_user + 4), orig_user + 4);
    }

    #[test]
    fn jsx_text_with_colons_and_questions_is_untouched() {
        let src = "// @flow\nexport function View(x: ?string) { return <p>Hello: ?world {(x: any)}</p>; }\n";
        let out = ts(src);
        assert!(out.contains("<p>Hello: ?world {(x as  any)}</p>"), "{out}");
    }
}
