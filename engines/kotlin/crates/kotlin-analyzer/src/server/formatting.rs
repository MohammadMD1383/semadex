//! `textDocument/formatting` by the formatter included here, which follows
//! the project's build, or by an external one from the settings: ktrs or
//! ktfmt reads the document on stdin and writes it formatted on stdout;
//! the difference is one edit. What the formatter says about a file it
//! can't format goes to the user, never to the log: it may quote the code.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use lsp_server::{ErrorCode, Request, Response};
use lsp_types::request::{Formatting, OnTypeFormatting, RangeFormatting, Request as _};
use serde_json::Value;
use vfs::LineIndex;

use super::convert;
use super::handlers::Snapshot;
use super::included_formatter;
use crate::log::Event;
use ide::Cancellable;

/// How long a formatter may take: ktfmt's jar starts a JVM.
const TIMEOUT: Duration = Duration::from_secs(20);

/// The most lines of a formatter's complaint shown to the user.
const COMPLAINT_LINES: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Formatter {
    /// ktfmt's output, natively: <https://github.com/Hexay/ktrs>.
    Ktrs,
    /// The original: <https://github.com/facebook/ktfmt>.
    Ktfmt,
}

impl Formatter {
    pub(crate) fn from_setting(setting: &str) -> Option<Formatter> {
        match setting {
            "ktrs" => Some(Formatter::Ktrs),
            "ktfmt" => Some(Formatter::Ktfmt),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Formatter::Ktrs => "ktrs",
            Formatter::Ktfmt => "ktfmt",
        }
    }

    /// The command line after the program: format stdin in `style`.
    fn arguments(self, style: Style) -> Vec<&'static str> {
        match self {
            Formatter::Ktrs => vec!["fmt", "--style", style.name(), "-"],
            Formatter::Ktfmt => {
                let style_flag = match style {
                    Style::Kotlinlang => "--kotlinlang-style",
                    Style::Meta => "--meta-style",
                    Style::Google => "--google-style",
                };
                vec![style_flag, "-"]
            }
        }
    }
}

/// ktfmt's styles, which ktrs has too.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Style {
    /// Kotlin's coding conventions: four-space indents.
    #[default]
    Kotlinlang,
    /// ktfmt's own default: two-space indents.
    Meta,
    Google,
}

impl Style {
    pub(crate) fn from_setting(setting: &str) -> Option<Style> {
        match setting {
            "kotlinlang" => Some(Style::Kotlinlang),
            "meta" => Some(Style::Meta),
            "google" => Some(Style::Google),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Style::Kotlinlang => "kotlinlang",
            Style::Meta => "meta",
            Style::Google => "google",
        }
    }
}

/// Where the formatter is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Program {
    /// Not said: the formatter's name, looked up on `PATH`.
    OnPath,
    Executable(PathBuf),
    /// A jar (ktfmt's `-with-dependencies` one), run by `java`.
    Jar(PathBuf),
}

impl Program {
    /// The program at `path`: a jar by its extension.
    pub(crate) fn at(path: PathBuf) -> Program {
        let is_jar = path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jar"));
        if is_jar {
            Program::Jar(path)
        } else {
            Program::Executable(path)
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Program::OnPath => "on-path",
            Program::Executable(_) => "executable",
            Program::Jar(_) => "jar",
        }
    }
}

/// How documents are formatted, from the client's settings.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(crate) enum FormattingConfig {
    /// semadex: nothing said: as the project's build does, by
    /// [`included_formatter`].
    #[default]
    AsProject,
    /// Formatting is left to something else: requests get no edits.
    Off,
    On(FormatterSetup),
}

impl FormattingConfig {
    /// For the log: the formatter's name, or `off`.
    pub(crate) fn formatter_name(&self) -> &'static str {
        match self {
            FormattingConfig::AsProject => "project",
            FormattingConfig::Off => "off",
            FormattingConfig::On(setup) => setup.formatter.name(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct FormatterSetup {
    pub(crate) formatter: Formatter,
    pub(crate) style: Style,
    pub(crate) program: Program,
}

impl FormatterSetup {
    /// Whether it runs as a `}` is typed: only a native formatter, ktrs —
    /// ktfmt runs on a JVM (as a jar, or a script on the `PATH` starting
    /// one), which takes a second or more to start on every brace.
    fn formats_as_typed(&self) -> bool {
        let native = self.formatter == Formatter::Ktrs;
        let in_jar = matches!(self.program, Program::Jar(_));
        native && !in_jar
    }

    fn command(&self) -> Command {
        let mut command = match &self.program {
            Program::OnPath => Command::new(self.formatter.name()),
            Program::Executable(path) => Command::new(path),
            Program::Jar(path) => {
                let mut java = Command::new(java());
                java.arg("-jar").arg(path);
                java
            }
        };
        command.args(self.formatter.arguments(self.style));
        command
    }

    /// What runs, for the user: the formatter, or `java` for its jar.
    fn program_name(&self) -> &'static str {
        match self.program {
            Program::Jar(_) => "java",
            Program::OnPath | Program::Executable(_) => self.formatter.name(),
        }
    }
}

/// `$JAVA_HOME/bin/java` when there is one, else `java` on `PATH`, else
/// a JDK's in `~/.jdks`.
fn java() -> PathBuf {
    project_model::jdk::JavaEnvironment::current()
        .runtime()
        .map_or_else(|| PathBuf::from("java"), |runtime| runtime.java())
}

/// Why a formatter gave no text.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The program isn't there.
    NotFound,
    NotStarted(std::io::ErrorKind),
    TimedOut,
    /// It ran and refused the file (a syntax error, say), saying why.
    Rejected {
        exit_code: Option<i32>,
        complaint: String,
    },
    NotUtf8,
}

impl Failure {
    fn outcome(&self) -> &'static str {
        match self {
            Failure::NotFound => "not-found",
            Failure::NotStarted(_) => "not-started",
            Failure::TimedOut => "timed-out",
            Failure::Rejected { .. } => "rejected",
            Failure::NotUtf8 => "not-utf8",
        }
    }

    fn message(&self, setup: &FormatterSetup) -> String {
        let formatter = setup.formatter.name();
        let program = setup.program_name();
        match self {
            Failure::NotFound if matches!(setup.program, Program::Jar(_)) => format!(
                "kotlin-analyzer: `java` wasn't found to run {formatter}'s jar; set JAVA_HOME"
            ),
            Failure::NotFound => format!(
                "kotlin-analyzer: {formatter} wasn't found; put it on PATH or set `formatting.path`"
            ),
            Failure::NotStarted(kind) => {
                format!("kotlin-analyzer: {program} couldn't be started: {kind}")
            }
            Failure::TimedOut => format!(
                "kotlin-analyzer: {formatter} took longer than {} s and was stopped",
                TIMEOUT.as_secs()
            ),
            Failure::Rejected { complaint, .. } if complaint.is_empty() => {
                format!("{formatter} couldn't format this file")
            }
            Failure::Rejected { complaint, .. } => {
                format!("{formatter} couldn't format this file:\n{complaint}")
            }
            Failure::NotUtf8 => format!("kotlin-analyzer: {formatter} wrote text that isn't UTF-8"),
        }
    }
}

/// The formatting requests: a document, a range, several ranges (LSP
/// 3.18), a character just typed.
pub(super) const METHODS: [&str; 4] = [
    Formatting::METHOD,
    RangeFormatting::METHOD,
    RANGES_FORMATTING,
    OnTypeFormatting::METHOD,
];

/// LSP 3.18's, which `lsp_types` doesn't have.
const RANGES_FORMATTING: &str = "textDocument/rangesFormatting";

/// The characters that format as they're typed: a `}` formats the block
/// it closes, a new line in a block comment gets its `*`.
pub(super) const TYPED_FIRST: &str = "}";
pub(super) const TYPED_MORE: &str = "\n";

/// What a request asks to have formatted.
enum Asked {
    Document,
    Ranges(Vec<lsp_types::Range>),
    /// `character` was just typed; `position` is after it.
    Typed {
        position: lsp_types::Position,
        character: String,
    },
}

impl Asked {
    fn of(request: Request) -> Result<Asked, String> {
        let parse_error = |error: serde_json::Error| error.to_string();
        match request.method.as_str() {
            Formatting::METHOD => Ok(Asked::Document),
            RangeFormatting::METHOD => {
                let params: lsp_types::DocumentRangeFormattingParams =
                    serde_json::from_value(request.params).map_err(parse_error)?;
                Ok(Asked::Ranges(vec![params.range]))
            }
            RANGES_FORMATTING => {
                #[derive(serde::Deserialize)]
                struct RangesParams {
                    ranges: Vec<lsp_types::Range>,
                }
                let params: RangesParams =
                    serde_json::from_value(request.params).map_err(parse_error)?;
                Ok(Asked::Ranges(params.ranges))
            }
            OnTypeFormatting::METHOD => {
                let params: lsp_types::DocumentOnTypeFormattingParams =
                    serde_json::from_value(request.params).map_err(parse_error)?;
                Ok(Asked::Typed {
                    position: params.text_document_position.position,
                    character: params.ch,
                })
            }
            other => Err(format!("unknown request {other}")),
        }
    }
}

/// What the text is to be formatted in.
enum Scope {
    Document,
    /// Whole lines: from a line's start to its last line's end.
    Lines(Vec<std::ops::Range<usize>>),
}

impl Scope {
    fn name(&self) -> &'static str {
        match self {
            Scope::Document => "document",
            Scope::Lines(_) => "lines",
        }
    }

    /// The edits that turn `old` into `new` within the scope: one for the
    /// document; for lines, each piece the formatter changed that touches
    /// them.
    fn replacements(&self, old: &str, new: &str) -> Vec<Replacement> {
        match self {
            Scope::Document => Replacement::between(old, new).into_iter().collect(),
            Scope::Lines(lines) => Replacement::pieces(old, new)
                .into_iter()
                .filter(|piece| lines.iter().any(|lines| piece.touches(lines)))
                .collect(),
        }
    }
}

/// How a formatting request is answered.
enum Answer {
    /// No edits: not a Kotlin file, formatting off, nothing to do here.
    Nothing,
    Edits(Vec<lsp_types::TextEdit>),
    /// Why the formatter gave no text, for the user.
    Failed(String),
}

pub(super) fn handle(snapshot: Snapshot, request: Request) -> Response {
    let id = request.id.clone();
    let asked = match Asked::of(request) {
        Ok(asked) => asked,
        Err(error) => return Response::new_err(id, ErrorCode::InvalidParams as i32, error),
    };
    match answer(&snapshot, asked) {
        Ok(Answer::Nothing) => Response::new_ok(id, Value::Null),
        Ok(Answer::Edits(edits)) => Response::new_ok(id, edits),
        Ok(Answer::Failed(message)) => {
            Response::new_err(id, ErrorCode::RequestFailed as i32, message)
        }
        Err(_cancelled) => super::handlers::CancelledAnswer::ContentModified.to(id),
    }
}

fn answer(snapshot: &Snapshot, asked: Asked) -> Cancellable<Answer> {
    let Some(file) = snapshot.request_file else {
        return Ok(Answer::Nothing);
    };
    let path = snapshot.paths.get(file.index());
    let Some(path) = path.filter(|path| is_kotlin(path)) else {
        return Ok(Answer::Nothing);
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(Answer::Nothing);
    };
    match asked {
        Asked::Document => Ok(format(snapshot, path, &text, &Scope::Document)),
        Asked::Ranges(ranges) => {
            let lines = ranges
                .iter()
                .map(|range| {
                    let start = convert::offset(&text, range.start, snapshot.encoding);
                    let end = convert::offset(&text, range.end, snapshot.encoding);
                    whole_lines(&text, start..end.max(start))
                })
                .collect();
            Ok(format(snapshot, path, &text, &Scope::Lines(lines)))
        }
        Asked::Typed {
            position,
            character,
        } => {
            let offset = convert::offset(&text, position, snapshot.encoding);
            typed(snapshot, file, path, &text, offset, &character)
        }
    }
}

/// What typing `character` just before `offset` formats.
fn typed(
    snapshot: &Snapshot,
    file: vfs::FileId,
    path: &Path,
    text: &str,
    offset: usize,
    character: &str,
) -> Cancellable<Answer> {
    if character == TYPED_MORE {
        let Some(continuation) = snapshot.analysis.comment_continuation(file, offset)? else {
            return Ok(Answer::Nothing);
        };
        let index = LineIndex::with_unit(text, snapshot.encoding);
        let edit = lsp_types::TextEdit {
            range: convert::range(&index, text, continuation.replaced),
            new_text: continuation.text,
        };
        return Ok(Answer::Edits(vec![edit]));
    }
    let formats_as_typed = match snapshot.formatting.as_ref() {
        FormattingConfig::On(setup) => setup.formats_as_typed(),
        FormattingConfig::AsProject => true,
        FormattingConfig::Off => false,
    };
    if character != TYPED_FIRST || !formats_as_typed {
        return Ok(Answer::Nothing);
    }
    let Some(block) = snapshot.analysis.closed_block(file, offset)? else {
        return Ok(Answer::Nothing);
    };
    let lines = whole_lines(text, block.start as usize..block.end as usize);
    // Code being typed is often not whole yet: a formatter refusing it
    // isn't worth telling.
    match format(snapshot, path, text, &Scope::Lines(vec![lines])) {
        Answer::Failed(_) => Ok(Answer::Nothing),
        answer => Ok(answer),
    }
}

/// The edits of `text` formatted by the configured formatter, within
/// `scope`.
fn format(snapshot: &Snapshot, path: &Path, text: &str, scope: &Scope) -> Answer {
    let setup = match snapshot.formatting.as_ref() {
        FormattingConfig::AsProject => return format_as_project(snapshot, path, text, scope),
        FormattingConfig::On(setup) => setup,
        FormattingConfig::Off => return Answer::Nothing,
    };
    let started = Instant::now();
    let formatted = run(setup.command(), text, TIMEOUT);
    let event = Event::debug("formatted")
        .text("formatter", setup.formatter.name())
        .text("style", setup.style.name())
        .text("program", setup.program.kind())
        .text("scope", scope.name())
        .duration("took", started.elapsed());
    match formatted {
        Ok(formatted) => {
            let (edits, replaced) = edits(snapshot, text, &formatted, scope);
            event
                .text("outcome", "formatted")
                .count("replaced", replaced)
                .emit();
            Answer::Edits(edits)
        }
        Err(failure) => {
            let mut event = event.text("outcome", failure.outcome());
            if let Failure::Rejected {
                exit_code: Some(exit_code),
                ..
            } = failure
            {
                event = event.number("exit-code", i64::from(exit_code));
            }
            event.emit();
            Answer::Failed(failure.message(setup))
        }
    }
}

/// semadex: as the project's build formats, without another program.
fn format_as_project(snapshot: &Snapshot, path: &Path, text: &str, scope: &Scope) -> Answer {
    let started = Instant::now();
    let answer = included_formatter::format(path.to_owned(), text.to_owned(), TIMEOUT);
    let event = Event::debug("formatted")
        .text("program", "included")
        .text("scope", scope.name())
        .duration("took", started.elapsed());
    let Some((formatter, formatted)) = answer else {
        event.text("outcome", "timed-out").emit();
        let seconds = TIMEOUT.as_secs();
        return Answer::Failed(format!("formatting took longer than {seconds} s"));
    };
    let event = event.text("formatter", formatter);
    match formatted {
        Ok(formatted) => {
            let (edits, replaced) = edits(snapshot, text, &formatted, scope);
            event
                .text("outcome", "formatted")
                .count("replaced", replaced)
                .emit();
            Answer::Edits(edits)
        }
        Err(complaint) => {
            event.text("outcome", "rejected").emit();
            Answer::Failed(format!("this file can't be formatted: {complaint}"))
        }
    }
}

/// The edits that turn `text` into `formatted` within `scope`, and how many
/// bytes they replace.
fn edits(
    snapshot: &Snapshot,
    text: &str,
    formatted: &str,
    scope: &Scope,
) -> (Vec<lsp_types::TextEdit>, usize) {
    let replacements = scope.replacements(text, formatted);
    let replaced = replacements
        .iter()
        .map(|replacement| replacement.range.len())
        .sum();
    let index = LineIndex::with_unit(text, snapshot.encoding);
    let edits = replacements
        .iter()
        .map(|replacement| replacement.edit(&index, text))
        .collect();
    (edits, replaced)
}

/// From the start of `range`'s first line to the end of its last (before
/// its line break); a range ending at a line's start ends on the line
/// before.
fn whole_lines(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let start = text[..range.start]
        .rfind('\n')
        .map_or(0, |line_break| line_break + 1);
    let ends_at_line_start = range.end > range.start && text[..range.end].ends_with('\n');
    let last = if ends_at_line_start {
        range.end - 1
    } else {
        range.end
    };
    let end = text[last..]
        .find('\n')
        .map_or(text.len(), |line_break| last + line_break);
    start..end
}

fn is_kotlin(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "kt" || extension == "kts")
}

/// `input` through `command`'s stdin, its stdout as text; it's stopped
/// after `timeout`.
fn run(mut command: Command, input: &str, timeout: Duration) -> Result<String, Failure> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Failure::NotFound,
            kind => Failure::NotStarted(kind),
        })?;
    // Written and read on threads of their own: a formatter may write
    // before it has read everything, and a full pipe would stop both.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.as_bytes().to_vec();
    std::thread::spawn(move || {
        // A formatter that exits without reading is answered by its status.
        let _ = stdin.write_all(&input);
    });
    let stdout = read_on_thread(child.stdout.take().expect("stdout is piped"));
    let stderr = read_on_thread(child.stderr.take().expect("stderr is piped"));
    let status = wait(&mut child, timeout)?;
    let output = stdout.join().unwrap_or_default();
    if !status.success() {
        let complaint = String::from_utf8_lossy(&stderr.join().unwrap_or_default())
            .lines()
            .take(COMPLAINT_LINES)
            .collect::<Vec<_>>()
            .join("\n");
        return Err(Failure::Rejected {
            exit_code: status.code(),
            complaint,
        });
    }
    String::from_utf8(output).map_err(|_| Failure::NotUtf8)
}

fn read_on_thread(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// The child's exit status, or `TimedOut` (and the child killed) once
/// `timeout` has passed.
fn wait(child: &mut Child, timeout: Duration) -> Result<ExitStatus, Failure> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::TimedOut);
            }
            Err(error) => {
                let _ = child.kill();
                return Err(Failure::NotStarted(error.kind()));
            }
        }
    }
}

/// The one edit that turns a text into its formatted form: what lies
/// between their common start and their common end.
#[derive(Debug, PartialEq, Eq)]
struct Replacement {
    /// Byte offsets in the old text.
    range: std::ops::Range<usize>,
    text: String,
}

impl Replacement {
    /// `None` when the texts are the same.
    fn between(old: &str, new: &str) -> Option<Replacement> {
        if old == new {
            return None;
        }
        let prefix: usize = old
            .chars()
            .zip(new.chars())
            .take_while(|(old_char, new_char)| old_char == new_char)
            .map(|(char, _)| char.len_utf8())
            .sum();
        // The common end, within what follows the common start in both.
        let suffix: usize = old[prefix..]
            .chars()
            .rev()
            .zip(new[prefix..].chars().rev())
            .take_while(|(old_char, new_char)| old_char == new_char)
            .map(|(char, _)| char.len_utf8())
            .sum();
        Some(Replacement {
            range: prefix..old.len() - suffix,
            text: new[prefix..new.len() - suffix].to_owned(),
        })
    }

    /// Each piece of `old` that `new` changes, the first first: the lines
    /// a line diff finds changed, each line on its own where as many lines
    /// replace them (then only what changed within it), else together (a
    /// formatter joined or split them).
    fn pieces(old: &str, new: &str) -> Vec<Replacement> {
        let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
        let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
        let mut codes = LineCodes::default();
        let old_coded = codes.encode(&old_lines);
        let new_coded = codes.encode(&new_lines);
        let line_starts: Vec<usize> = std::iter::once(0)
            .chain(old_lines.iter().scan(0, |end, line| {
                *end += line.len();
                Some(*end)
            }))
            .collect();
        let mut pieces = Vec::new();
        let mut changed = ChangedLines::default();
        let (mut old_line, mut new_line) = (0, 0);
        for chunk in dissimilar::diff(&old_coded, &new_coded) {
            match chunk {
                dissimilar::Chunk::Equal(equal) => {
                    pieces.extend(changed.take_pieces(&old_lines, &new_lines, &line_starts));
                    let count = equal.chars().count();
                    old_line += count;
                    new_line += count;
                    changed = ChangedLines::at(old_line, new_line);
                }
                dissimilar::Chunk::Delete(deleted) => {
                    old_line += deleted.chars().count();
                    changed.old.end = old_line;
                }
                dissimilar::Chunk::Insert(inserted) => {
                    new_line += inserted.chars().count();
                    changed.new.end = new_line;
                }
            }
        }
        pieces.extend(changed.take_pieces(&old_lines, &new_lines, &line_starts));
        pieces
    }

    /// Whether the piece changes `lines` (their last line break counted
    /// in), or inserts within them.
    fn touches(&self, lines: &std::ops::Range<usize>) -> bool {
        let inserts_within = self.range.is_empty()
            && lines.start <= self.range.start
            && self.range.start <= lines.end;
        let overlaps = self.range.start <= lines.end && lines.start < self.range.end;
        inserts_within || overlaps
    }

    fn edit(&self, index: &LineIndex, old: &str) -> lsp_types::TextEdit {
        lsp_types::TextEdit {
            range: lsp_types::Range::new(
                convert::position(index, old, self.range.start),
                convert::position(index, old, self.range.end),
            ),
            new_text: self.text.clone(),
        }
    }
}

/// Lines as characters, one per distinct line, for a line diff with a
/// character diff.
#[derive(Default)]
struct LineCodes<'text> {
    codes: rustc_hash::FxHashMap<&'text str, char>,
}

impl<'text> LineCodes<'text> {
    fn encode(&mut self, lines: &[&'text str]) -> String {
        lines
            .iter()
            .map(|line| {
                let next = self.codes.len() as u32;
                *self.codes.entry(line).or_insert_with(|| {
                    // Past the surrogates: every code is a `char`.
                    char::from_u32(0x1_0000 + next).unwrap_or(char::REPLACEMENT_CHARACTER)
                })
            })
            .collect()
    }
}

/// The old lines a line diff found replaced by the new ones.
#[derive(Default)]
struct ChangedLines {
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
}

impl ChangedLines {
    fn at(old_line: usize, new_line: usize) -> ChangedLines {
        ChangedLines {
            old: old_line..old_line,
            new: new_line..new_line,
        }
    }

    /// The pieces replacing these lines; none when nothing changed.
    fn take_pieces(
        &mut self,
        old_lines: &[&str],
        new_lines: &[&str],
        line_starts: &[usize],
    ) -> Vec<Replacement> {
        let changed = std::mem::take(self);
        let old_count = changed.old.len();
        let one_for_one = old_count == changed.new.len();
        if one_for_one {
            return changed
                .old
                .zip(changed.new)
                .filter_map(|(old_line, new_line)| {
                    let within = Replacement::between(old_lines[old_line], new_lines[new_line])?;
                    let start = line_starts[old_line];
                    Some(Replacement {
                        range: start + within.range.start..start + within.range.end,
                        text: within.text,
                    })
                })
                .collect();
        }
        let start = line_starts[changed.old.start];
        let end = line_starts[changed.old.end];
        vec![Replacement {
            range: start..end,
            text: new_lines[changed.new].concat(),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &str, replacement: &Replacement) -> String {
        let mut text = old.to_owned();
        text.replace_range(replacement.range.clone(), &replacement.text);
        text
    }

    #[test]
    fn the_edit_spans_only_what_formatting_changed() {
        let old = "fun main() {\n  val x=1\n  println(x)\n}\n";
        let new = "fun main() {\n    val x = 1\n    println(x)\n}\n";
        let replacement = Replacement::between(old, new).unwrap();
        assert_eq!(&old[replacement.range.clone()], "val x=1\n");
        assert_eq!(replacement.text, "  val x = 1\n  ");
        assert_eq!(apply(old, &replacement), new);
        assert_eq!(Replacement::between(old, old), None);
    }

    #[test]
    fn the_edit_keeps_to_whole_characters_and_counts_columns_in_the_clients_unit() {
        // `é` and `è` share their first UTF-8 byte: a byte comparison would
        // split them.
        let old = "val 😀 = \"é\"\n";
        let new = "val 😀 = \"è\"\n";
        let replacement = Replacement::between(old, new).unwrap();
        assert_eq!(apply(old, &replacement), new);
        assert_eq!(replacement.text, "è");
        let utf16 = replacement.edit(&LineIndex::with_unit(old, vfs::ColumnUnit::Utf16), old);
        assert_eq!(utf16.range.start, lsp_types::Position::new(0, 10));
        let utf8 = replacement.edit(&LineIndex::with_unit(old, vfs::ColumnUnit::Utf8), old);
        assert_eq!(utf8.range.start, lsp_types::Position::new(0, 12));
        // Repeated text: the common start and end don't overlap.
        let repeated = Replacement::between("aaa", "aaaa").unwrap();
        assert_eq!(apply("aaa", &repeated), "aaaa");
    }

    #[test]
    fn a_range_gets_the_pieces_formatting_changed_on_its_lines_only() {
        let old = "fun main() {\nval first=1\nval second=2\nval third=3\n}\n";
        let new = "fun main() {\n    val first = 1\n    val second = 2\n    val third = 3\n}\n";
        let second_line = |text: &str| {
            let start = text.find("val second").unwrap();
            whole_lines(text, start..start)
        };
        let lines = second_line(old);
        assert_eq!(&old[lines.clone()], "val second=2");
        let edited = Scope::Lines(vec![lines]).replacements(old, new);
        let mut text = old.to_owned();
        for replacement in edited.iter().rev() {
            text.replace_range(replacement.range.clone(), &replacement.text);
        }
        assert_eq!(
            text,
            "fun main() {\nval first=1\n    val second = 2\nval third=3\n}\n"
        );
        // Every piece, applied, is the formatted text.
        let mut text = old.to_owned();
        for piece in Replacement::pieces(old, new).iter().rev() {
            text.replace_range(piece.range.clone(), &piece.text);
        }
        assert_eq!(text, new);
        assert_eq!(Scope::Document.replacements(old, old), Vec::new());
        // Lines joined: they're replaced together.
        let joined = Replacement::pieces("call(\n  x\n)\nnext\n", "call(x)\nnext\n");
        assert_eq!(
            joined,
            vec![Replacement {
                range: 0..12,
                text: "call(x)\n".to_owned()
            }]
        );
    }

    #[test]
    fn only_a_native_formatter_runs_as_a_brace_is_typed() {
        let setup = |formatter: Formatter, program: Program| FormatterSetup {
            formatter,
            style: Style::Kotlinlang,
            program,
        };
        assert!(setup(Formatter::Ktrs, Program::OnPath).formats_as_typed());
        assert!(setup(Formatter::Ktrs, Program::Executable("ktrs".into())).formats_as_typed());
        assert!(!setup(Formatter::Ktfmt, Program::OnPath).formats_as_typed());
        assert!(!setup(Formatter::Ktfmt, Program::Jar("ktfmt.jar".into())).formats_as_typed());
    }

    #[test]
    fn a_selection_formats_the_whole_lines_it_touches() {
        let text = "one\ntwo\nthree\n";
        let two = text.find("two").unwrap();
        // Inside a line, from a line's start to the next's, across lines.
        assert_eq!(&text[whole_lines(text, two + 1..two + 2)], "two");
        assert_eq!(&text[whole_lines(text, two..two + 4)], "two");
        assert_eq!(&text[whole_lines(text, 1..two + 1)], "one\ntwo");
        assert_eq!(&text[whole_lines(text, text.len()..text.len())], "");
        let lines = whole_lines(text, two..two);
        let inserted_at_start = Replacement {
            range: lines.start..lines.start,
            text: "    ".to_owned(),
        };
        let next_line_changed = Replacement {
            range: lines.end + 1..lines.end + 2,
            text: "T".to_owned(),
        };
        let line_break_removed = Replacement {
            range: lines.end..lines.end + 1,
            text: String::new(),
        };
        let previous_line_changed = Replacement {
            range: 0..two,
            text: "ONE\n".to_owned(),
        };
        assert!(inserted_at_start.touches(&lines));
        assert!(line_break_removed.touches(&lines));
        assert!(!next_line_changed.touches(&lines));
        assert!(!previous_line_changed.touches(&lines));
    }

    #[test]
    fn each_formatter_is_asked_for_the_style_on_stdin() {
        let ktrs = FormatterSetup {
            formatter: Formatter::Ktrs,
            style: Style::Kotlinlang,
            program: Program::OnPath,
        };
        let command = ktrs.command();
        assert_eq!(command.get_program(), "ktrs");
        let arguments: Vec<_> = command.get_args().collect();
        assert_eq!(arguments, ["fmt", "--style", "kotlinlang", "-"]);

        let ktfmt = FormatterSetup {
            formatter: Formatter::Ktfmt,
            style: Style::Google,
            program: Program::at(PathBuf::from("/tools/ktfmt-0.65-with-dependencies.jar")),
        };
        let command = ktfmt.command();
        let program = PathBuf::from(command.get_program());
        assert_eq!(
            program.file_stem().unwrap(),
            "java",
            "{}",
            program.display()
        );
        let arguments: Vec<_> = command.get_args().collect();
        assert_eq!(
            arguments,
            [
                "-jar",
                "/tools/ktfmt-0.65-with-dependencies.jar",
                "--google-style",
                "-"
            ]
        );
        assert_eq!(
            Program::at(PathBuf::from("/tools/ktfmt")),
            Program::Executable(PathBuf::from("/tools/ktfmt"))
        );
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    // The formatters are shell scripts.
    #[cfg(unix)]
    #[test]
    fn a_formatter_gets_the_text_on_stdin_and_its_failures_are_told_apart() {
        let big = "x".repeat(1 << 18);
        assert_eq!(run(shell("cat"), &big, TIMEOUT).unwrap(), big);
        assert_eq!(
            run(shell("echo 'line 1: bad' >&2; exit 3"), "", TIMEOUT),
            Err(Failure::Rejected {
                exit_code: Some(3),
                complaint: "line 1: bad".to_owned()
            })
        );
        assert_eq!(
            run(shell("sleep 5"), "", Duration::from_millis(100)),
            Err(Failure::TimedOut)
        );
        assert_eq!(
            run(Command::new("/no/such/formatter"), "", TIMEOUT),
            Err(Failure::NotFound)
        );
        assert_eq!(
            run(shell("printf '\\377'"), "", TIMEOUT),
            Err(Failure::NotUtf8)
        );
    }
}
