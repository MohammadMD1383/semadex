//! Finds what the project's documentation says about a name: Sphinx roles and directives, mkdocstrings,
//! full names, and code blocks. Prose is left alone.

use crate::names::Names;
use crate::text;
use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::SystemPathBuf;
use ruff_text_size::TextRange;
use rustc_hash::{FxHashMap, FxHashSet};
use std::ops::Range;
use ty_project::{Db as _, ProjectDatabase};

/// Larger files are data, not something that people wrote.
const LONGEST: u64 = 2_000_000;

/// The documentation of the project, and whether it tells about old versions.
pub fn files(db: &ProjectDatabase) -> Vec<(File, bool)> {
    let root = db.project().root(db);
    let mut out = Vec::new();
    for f in ignore::WalkBuilder::new(root.as_std_path()).build().flatten() {
        let Ok(path) = SystemPathBuf::from_path_buf(f.path().to_path_buf()) else { continue };
        let stem = path.file_stem().unwrap_or("").to_lowercase();
        let is_text = match path.extension() {
            Some("md" | "rst" | "mdx") => true,
            Some("txt") => !["requirement", "constraint", "license", "copying", "cmakelists", "robots"].iter().any(|n| stem.contains(n)),
            _ => false,
        };
        if !is_text || !f.file_type().is_some_and(|t| t.is_file()) || f.metadata().is_ok_and(|m| m.len() > LONGEST) {
            continue;
        }
        let below = path.strip_prefix(root).map_or_else(|_| path.to_string(), |p| p.to_string()).to_lowercase();
        let is_history = ["changelog", "changes", "history", "news", "release"].iter().any(|w| stem.contains(w) || below.contains(&format!("{w}s/")) || below.contains(&format!("{w}/")));
        if let Ok(file) = system_path_to_file(db, &path) {
            out.push((file, is_history));
        }
    }
    out.sort_by(|(a, _), (b, _)| a.path(db).as_str().cmp(b.path(db).as_str()));
    out
}

/// What gets another name.
pub struct Thing<'a> {
    pub db: &'a ProjectDatabase,
    pub names: &'a Names,
    pub old: &'a str,
    /// Where it is defined, by full names: `pkg.mod.name`. For a member those of its classes.
    pub full: FxHashSet<String>,
    pub is_member: bool,
    /// The class of a member, or the thing itself, by its short name: whether nothing else in the project has that.
    pub is_only_one: &'a dyn Fn(&str) -> bool,
    /// Whether classes of the project have something of that name too.
    pub is_also_member: bool,
}

impl Thing<'_> {
    /// The full name of what a path leads to, through all modules that hand it on.
    fn origin(&self, path: &str) -> String {
        let mut end = path.len();
        loop {
            if self.names.is_module(self.db, &path[..end]) {
                return self.names.origin(self.db, &path[..end], path[end..].trim_start_matches('.'));
            }
            match path[..end].rfind('.') {
                Some(i) => end = i,
                None => return path.to_string(),
            }
        }
    }

    /// Whether this full name, which ends with the old one, is it.
    fn is(&self, full: &str) -> bool {
        match full.rsplit_once('.') {
            Some((of, _)) if self.is_member => self.is_owner(of),
            Some(_) if !self.is_member => self.full.contains(&self.origin(full)),
            _ => false,
        }
    }

    fn is_owner(&self, class: &str) -> bool {
        self.is_member && self.full.contains(&self.origin(class))
    }

    /// Where in a path the name stands, if the path leads to it from one of these places.
    fn within(&self, path: &str, from: &[&str]) -> Option<Range<usize>> {
        let mut at = 0;
        for part in path.split('.') {
            let end = at + part.len();
            if part == self.old && from.iter().any(|f| self.is(&if f.is_empty() { path[..end].to_string() } else { format!("{f}.{}", &path[..end]) })) {
                return Some(at..end);
            }
            at = end + 1;
        }
        None
    }

    /// The same for a short path such as `Class.name`, which code around it doesn't explain.
    fn shortly(&self, path: &str, role: Option<&str>) -> Option<Range<usize>> {
        let is_of_module = role.is_some_and(|r| !matches!(r, "obj" | "any"));
        if !self.is_member && self.is_also_member && !path.contains('.') && !is_of_module {
            return None;
        }
        let mut at = 0;
        let parts: Vec<&str> = path.split('.').collect();
        for (i, part) in parts.iter().enumerate() {
            if *part == self.old {
                let is_it = if self.is_member { i == 1 && (self.is_only_one)(parts[0]) } else { i == 0 && (self.is_only_one)(part) };
                return is_it.then(|| at..at + part.len());
            }
            at += part.len() + 1;
        }
        None
    }
}

fn is_part(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `a.b.c` everywhere in a line, with what stands around it.
fn paths(line: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices().chain([(line.len(), ' ')]) {
        let continues = is_part(c) || c == '.' && start.is_some() && line[i + 1..].starts_with(|c: char| is_part(c));
        match start {
            None if is_part(c) && !c.is_numeric() => start = Some(i),
            Some(s) if !continues => {
                out.push(s..i);
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// What the lines before say about names in code.
#[derive(Default)]
struct Code {
    /// What imports bind, by full name.
    imported: FxHashMap<String, String>,
    /// Variables that hold an object with the member.
    objects: FxHashSet<String>,
    /// Classes defined here that inherit it: the indentation and the name.
    heir: Option<usize>,
    /// `from a import (`, up to the closing one.
    open: Option<String>,
}

pub struct Mentions {
    pub certain: Vec<TextRange>,
    /// Lines that may mean it.
    pub unsure: Vec<usize>,
}

struct Reader<'a> {
    t: &'a Thing<'a>,
    module: String,
    /// The indentation of a directive that describes a class, and its path.
    class: Option<(usize, String)>,
    code: Code,
    certain: Vec<Range<usize>>,
    unsure: Vec<usize>,
}

/// How a text is written.
#[derive(Clone, PartialEq)]
pub enum Format {
    Markdown,
    Restructured,
    /// Either, of which only the examples are read. With what the names of its module mean.
    Docstring(FxHashMap<String, String>),
}

/// Where the text names the thing.
pub fn mentions(t: &Thing, text: &str, format: Format, is_history: bool) -> Mentions {
    let has_fences = format != Format::Restructured;
    let has_blocks = format != Format::Markdown;
    let is_only_code = matches!(format, Format::Docstring(_));
    let code = if let Format::Docstring(imported) = format { Code { imported, ..Code::default() } } else { Code::default() };
    let mut r = Reader { t, module: String::new(), class: None, code, certain: vec![], unsure: vec![] };
    let mut fence: Option<(String, bool)> = None;
    // A literal block of reStructuredText: the indentation of what announced it.
    let mut block: Option<usize> = None;
    let mut at = 0;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let start = at;
        at += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if has_fences && let Some(mark) = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m)) {
            fence = match &fence {
                Some((open, _)) if open == mark => None,
                Some(_) => fence,
                None => {
                    let language = trimmed.trim_start_matches(['`', '~', '{', ' ', '.']).to_lowercase();
                    Some((mark.to_string(), language.is_empty() || ["py", "ipython", "console"].iter().any(|l| language.starts_with(l))))
                }
            };
            continue;
        }
        if block.is_some_and(|b| !trimmed.is_empty() && indent <= b) {
            block = None;
        }
        let prompt = [">>> ", "... "].into_iter().find(|p| trimmed.starts_with(p));
        let is_code = prompt.is_some() || fence.as_ref().is_some_and(|(_, is_python)| *is_python) || block.is_some();
        if is_code {
            let skip = prompt.map_or(0, |p| indent + p.len());
            r.code_line(&line[skip..], start + skip, n, is_history);
            continue;
        }
        if fence.is_some() || trimmed.is_empty() {
            continue;
        }
        if r.class.as_ref().is_some_and(|(i, _)| indent <= *i) {
            r.class = None;
        }
        if has_blocks {
            let is_python = |rest: &str| rest.is_empty() || rest.starts_with("py") || rest.starts_with("default");
            let code = trimmed.strip_prefix(".. ").and_then(|d| d.split_once("::")).filter(|(d, _)| matches!(*d, "code-block" | "sourcecode" | "code"));
            match code {
                Some((_, language)) if is_python(language.trim()) => block = Some(indent),
                None if trimmed.ends_with("::") && !trimmed.starts_with("..") => block = Some(indent),
                _ => {}
            }
        }
        if !is_only_code && !r.directive(line, indent, start) {
            r.prose(line, start, n, is_history);
        }
    }
    r.certain.sort_by_key(|x| x.start);
    r.certain.dedup();
    r.unsure.dedup();
    let range = |x: &Range<usize>| TextRange::new(text::size(x.start), text::size(x.end));
    Mentions { certain: r.certain.iter().map(range).collect(), unsure: r.unsure }
}

impl Reader<'_> {
    fn contexts(&self) -> Vec<String> {
        let mut out = vec![String::new()];
        if !self.module.is_empty() {
            out.push(self.module.clone());
        }
        if let Some((_, c)) = &self.class {
            out.push(c.clone());
            if !self.module.is_empty() {
                out.push(format!("{}.{c}", self.module));
            }
        }
        out
    }

    fn look(&mut self, path: &str, start: usize) -> bool {
        let contexts = self.contexts();
        let found = self.t.within(path, &contexts.iter().map(String::as_str).collect::<Vec<_>>());
        if let Some(x) = &found {
            self.certain.push(start + x.start..start + x.end);
        }
        found.is_some()
    }

    /// `.. autoclass:: a.B`, `::: a.B` and what stands below them. False for any other line.
    fn directive(&mut self, line: &str, indent: usize, start: usize) -> bool {
        let trimmed = &line[indent..];
        // `:members: run, stop`
        if self.class.is_some() && let Some(rest) = trimmed.strip_prefix(':')
            && let Some((option, _)) = rest.split_once(':')
            && matches!(option, "members" | "exclude-members" | "special-members" | "private-members")
        {
            let from = indent + option.len() + 2;
            for p in paths(&line[from..]) {
                self.look(&line[from + p.start..from + p.end], start + from + p.start);
            }
            return true;
        }
        let (kind, name) = if let Some(name) = trimmed.strip_prefix("::: ") {
            ("class", name)
        } else if let Some((kind, name)) = trimmed.strip_prefix(".. ").and_then(|d| d.split_once("::")) {
            (kind.trim_start_matches("py:"), name)
        } else {
            return false;
        };
        let name_at = line.len() - name.trim_start().len();
        let path = name.trim_start().split(|c: char| !is_part(c) && c != '.').next().unwrap_or("");
        match kind {
            "module" | "currentmodule" | "automodule" => {
                self.module = path.to_string();
                self.look(path, start + name_at);
                self.class = (kind == "automodule").then(|| (indent, String::new()));
            }
            "class" | "autoclass" | "exception" | "autoexception" => {
                self.look(path, start + name_at);
                self.class = Some((indent, path.to_string()));
            }
            "function" | "method" | "attribute" | "data" | "property" | "decorator" | "decoratormethod" | "classmethod" | "staticmethod" | "autofunction" | "automethod" | "autoattribute"
            | "autodata" | "autodecorator" | "autoproperty" => {
                self.look(path, start + name_at);
            }
            _ => return false,
        }
        true
    }

    fn prose(&mut self, line: &str, start: usize, n: usize, is_history: bool) {
        let mut done: Vec<Range<usize>> = Vec::new();
        let mut from = 0;
        while let Some(i) = line[from..].find('`') {
            let open = from + i;
            let ticks = line[open..].len() - line[open..].trim_start_matches('`').len();
            let inner_at = open + ticks;
            let Some(len) = line[inner_at..].find('`') else { break };
            from = (inner_at + len + ticks).min(line.len());
            while !line.is_char_boundary(from) {
                from += 1;
            }
            let inner = &line[inner_at..inner_at + len];
            // `` :meth:`the title <a.b>` ``
            let role = line[..open].strip_suffix(':').and_then(|l| l.rsplit_once(':')).map(|(_, r)| r).filter(|r| !r.is_empty() && r.chars().all(char::is_alphanumeric));
            let is_role = role.is_some();
            let (shift, target) = match inner.rfind('<') {
                Some(i) if is_role && inner.ends_with('>') => (i + 1, &inner[i + 1..inner.len() - 1]),
                _ => (0, inner),
            };
            done.push(inner_at..inner_at + len);
            let path = target.trim_start_matches(['~', '!', '.']);
            let shift = inner_at + shift + target.len() - path.len();
            let path = path.split('(').next().unwrap_or("");
            if !path.split('.').any(|p| p == self.t.old) || !path.chars().all(|c| is_part(c) || c == '.') || is_history && !is_role {
                continue;
            }
            // `:meth:` is never a function of a module, and the other way around.
            if role.is_some_and(|r| if self.t.is_member { matches!(r, "func" | "class" | "exc" | "mod") } else { path.ends_with(self.t.old) && matches!(r, "meth" | "attr" | "mod") }) {
                continue;
            }
            let is_found = if is_role { self.look(path, start + shift) } else { self.t.within(path, &[""]).map(|x| self.certain.push(start + shift + x.start..start + shift + x.end)).is_some() };
            if is_found {
                continue;
            }
            match self.t.shortly(path, role) {
                Some(x) => self.certain.push(start + shift + x.start..start + shift + x.end),
                None if !is_history && !path.contains('.') => self.unsure.push(n),
                None => {}
            }
        }
        if is_history {
            return;
        }
        for p in paths(line) {
            let path = &line[p.clone()];
            if !path.contains('.') || done.iter().any(|d| d.contains(&p.start)) || is_address(line, &p) || !path.split('.').any(|x| x == self.t.old) {
                continue;
            }
            if let Some(x) = self.t.within(path, &[""]) {
                self.certain.push(start + p.start + x.start..start + p.start + x.end);
            }
        }
    }

    fn code_line(&mut self, line: &str, start: usize, n: usize, is_history: bool) {
        if is_history {
            return;
        }
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if !trimmed.is_empty() && self.code.heir.is_some_and(|i| indent <= i) {
            self.code.heir = None;
        }
        let old = self.t.old;
        // `from a import b as c, d`
        let (module, names_at) = match (&self.code.open, trimmed.strip_prefix("from ").and_then(|r| r.split_once(" import"))) {
            (Some(m), _) => (Some(m.clone()), 0),
            (None, Some((m, rest))) => (Some(m.trim().to_string()), line.len() - rest.len()),
            _ => (None, 0),
        };
        if let Some(module) = module {
            let rest = line[names_at..].split('#').next().unwrap_or("");
            self.code.open = if rest.contains(')') { None } else if rest.contains('(') || self.code.open.is_some() { Some(module.clone()) } else { None };
            if names_at > 0 && let Some(x) = self.t.within(&module, &[""]) {
                let at = line.find(&module).unwrap_or(0);
                self.certain.push(start + at + x.start..start + at + x.end);
            }
            let mut words = paths(rest).into_iter().peekable();
            while let Some(w) = words.next() {
                let name = &rest[w.clone()];
                let full = format!("{module}.{name}");
                let is_it = name == old && !self.t.is_member && self.t.is(&full);
                if is_it {
                    self.certain.push(start + names_at + w.start..start + names_at + w.end);
                }
                let mut bound = name;
                if words.peek().is_some_and(|a| &rest[a.start..a.end] == "as") {
                    words.next();
                    if let Some(a) = words.next() {
                        bound = &rest[a];
                    }
                }
                self.code.imported.insert(bound.to_string(), full);
            }
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("import ") {
            for part in rest.split(',') {
                if let Some((module, name)) = part.split_once(" as ") {
                    self.code.imported.insert(name.trim().to_string(), module.trim().to_string());
                }
            }
        }
        if let Some(rest) = trimmed.strip_prefix("class ")
            && let Some((_, bases)) = rest.split_once('(')
            && paths(bases).into_iter().any(|b| self.is_class(&bases[b]))
        {
            self.code.heir = Some(indent);
        }
        let all = paths(line);
        for (i, p) in all.iter().enumerate() {
            let path = &line[p.clone()];
            if in_string(line, p.start) || is_address(line, p) {
                continue;
            }
            // `app = Flask(…)`, `with Client() as client`
            if line[p.end..].starts_with('(') && self.t.is_member {
                let before = line[..p.start].trim_end().trim_end_matches("await").trim_end();
                let name = match before.strip_suffix('=') {
                    Some(b) => all[..i].iter().find(|x| x.end == b.trim_end().len()).map(|x| &line[x.clone()]),
                    None if before.ends_with("with") => line[p.end..].split_once(" as ").and_then(|(_, r)| paths(r).first().map(|x| &r[x.clone()])),
                    None => None,
                };
                if let Some(name) = name {
                    if self.is_class(path) { self.code.objects.insert(name.to_string()) } else { self.code.objects.remove(name) };
                }
            }
            if !path.split('.').any(|x| x == old) {
                continue;
            }
            let (first, rest) = path.split_once('.').unwrap_or((path, ""));
            let next = line[p.end..].trim_start();
            let is_set = rest.is_empty() && next.starts_with('=') && !next.starts_with("==");
            let is_class = self.t.is_member && self.is_class(first);
            // `Cart().total()`
            let is_made = self.t.is_member && first == old && self.is_made(&line[..p.start]);
            let mut push = |x: Range<usize>| self.certain.push(start + p.start + x.start..start + p.start + x.end);
            if self.t.is_member {
                let member = first.len() + 1..first.len() + 1 + old.len();
                let is_own = self.code.heir.is_some() && first == "self";
                if rest.split('.').next() == Some(old) && (self.code.objects.contains(first) || is_own || is_class) {
                    push(member);
                } else if let Some(x) = self.t.within(path, &[""]) {
                    push(x);
                } else if is_made || rest.is_empty() && self.code.heir.is_some_and(|i| i < p.start) && line[..p.start].trim_end().ends_with("def") {
                    push(0..old.len());
                } else if !rest.is_empty() && rest.split('.').any(|x| x == old) || line[..p.start].ends_with('.') {
                    self.unsure.push(n);
                }
                continue;
            }
            if let Some(x) = self.t.within(path, &[""]) {
                push(x);
            } else if ["def", "class"].iter().any(|w| line[..p.start].trim_end().ends_with(w)) {
                // Another one, which hides it where it stands at the top.
                if indent == 0 {
                    self.code.imported.insert(old.to_string(), String::new());
                }
            } else if first == old && !line[..p.start].ends_with('.') {
                match self.code.imported.get(old) {
                    // Another variable of that name, or the name of an argument.
                    _ if is_set => {
                        if indent == p.start {
                            self.code.imported.insert(old.to_string(), String::new());
                        }
                    }
                    Some(full) if self.t.is(full) => push(0..old.len()),
                    Some(_) => {}
                    None => self.unsure.push(n),
                }
            } else if let Some(full) = self.code.imported.get(first) {
                let whole = format!("{full}.{rest}");
                if let Some(x) = self.t.within(&whole, &[""]).filter(|x| x.start > full.len()) {
                    push(x.start - full.len() + first.len()..x.end - full.len() + first.len());
                }
            }
        }
    }

    /// Whether what stands before is `Cart(…).`, of a class that has the member.
    fn is_made(&self, before: &str) -> bool {
        let Some(call) = before.strip_suffix('.').filter(|b| b.ends_with(')')) else { return false };
        let mut depth = 0;
        let open = call.char_indices().rev().find(|(_, c)| {
            depth += match c {
                ')' => 1,
                '(' => -1,
                _ => 0,
            };
            depth == 0
        });
        open.is_some_and(|(i, _)| paths(&call[..i]).last().is_some_and(|p| p.end == i && self.is_class(&call[p.clone()])))
    }

    /// Whether a name in code is a class that has the member.
    fn is_class(&self, path: &str) -> bool {
        let (first, rest) = path.split_once('.').unwrap_or((path, ""));
        let full = self.code.imported.get(first).cloned().unwrap_or_else(|| first.to_string());
        self.t.is_owner(&if rest.is_empty() { full } else { format!("{full}.{rest}") })
    }
}

/// Part of a path or an address: `https://a.b/c`, `src/a.b`, `me@a.b`.
fn is_address(line: &str, p: &Range<usize>) -> bool {
    line[..p.start].ends_with(['/', '\\', '@', '-']) && !line[..p.start].ends_with(" -") && !line[..p.start].trim_start().is_empty() && !line[..p.start].trim().chars().all(|c| c == '@')
        || line[p.end..].starts_with('/')
        || line[..p.start].ends_with("://")
}

/// Whether a quote before this place is still open.
fn in_string(line: &str, at: usize) -> bool {
    let mut quote = None;
    let mut is_escaped = false;
    for c in line[..at].chars() {
        match quote {
            _ if is_escaped => is_escaped = false,
            Some(_) if c == '\\' => is_escaped = true,
            Some(q) if q == c => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return true,
            _ => {}
        }
    }
    quote.is_some()
}

/// The text of a file of documentation, where it has the word.
pub fn with_word(db: &ProjectDatabase, file: File, word: &str) -> Option<String> {
    let source = source_text(db, file);
    text::has_word(source.as_str(), word).then(|| source.as_str().to_string())
}
