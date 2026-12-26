//! `workspace/willRenameFiles`: PHPantom changes the namespace and the class; here come the paths that
//! are written in the code and in `composer.json`.

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;
use mago_syntax::parser::parse_file;
use mago_syntax::walker::{MutWalker, walk_construct_mut, walk_expression_mut};
use phpantom_lsp::Backend;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use tower_lsp_server::LanguageServer;
use tower_lsp_server::gen_lsp_types::*;
use tower_lsp_server::jsonrpc::Result;

use crate::text::Lines;

/// What stands at a place of a file, and what has to.
type Change = (usize, usize, String);

struct Moves(Vec<(PathBuf, PathBuf)>);

impl Moves {
    /// Where a path is afterwards.
    fn of(&self, p: &Path) -> PathBuf {
        let moved = self.0.iter().find_map(|(old, new)| Some((p.strip_prefix(old).ok()?, new)));
        moved.map_or(p.to_path_buf(), |(rest, new)| if rest.as_os_str().is_empty() { new.clone() } else { new.join(rest) })
    }
}

pub async fn will_rename(b: &Backend, params: RenameFilesParams) -> Result<Option<WorkspaceEdit>> {
    let path = |uri: &str| uri.parse::<Uri>().ok()?.to_file_path().ok();
    let moves = Moves(params.files.iter().filter_map(|f| Some((path(f.old_uri.as_str())?, path(f.new_uri.as_str())?))).collect());
    let edit = b.will_rename_files(params).await?;
    let Some(root) = b.workspace_root().read().clone() else { return Ok(edit) };
    let found = tokio::task::block_in_place(|| changes(&root, &moves));
    if found.is_empty() {
        return Ok(edit);
    }
    let mut edit = edit.unwrap_or_default();
    let all = edit.changes.get_or_insert_default();
    for (uri, more) in found {
        all.entry(uri).or_default().extend(more);
    }
    Ok(Some(edit))
}

fn changes(root: &Path, moves: &Moves) -> HashMap<Uri, Vec<TextEdit>> {
    let mut files = BTreeSet::new();
    php_files(root, &mut files);
    let mut all = HashMap::new();
    let mut add = |file: &Path, text: &str, found: Vec<Change>| {
        if !found.is_empty()
            && let Ok(uri) = Uri::from_file_path(file)
        {
            let lines = Lines::new(text);
            let one = |(from, to, new_text)| TextEdit { range: Range { start: lines.position(from), end: lines.position(to) }, new_text };
            all.insert(uri, found.into_iter().map(one).collect::<Vec<_>>());
        }
    };
    for f in files {
        // An offset in a file of another encoding would be wrong after a conversion.
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        if ["__DIR__", "__dir__", "__FILE__", "__file__", "include", "require", "INCLUDE", "REQUIRE"].iter().any(|w| text.contains(w)) {
            let found = in_code(&f, &text, root, moves);
            add(&f, &text, found);
        }
    }
    let dirs: BTreeSet<&Path> = moves.0.iter().flat_map(|(old, _)| old.ancestors().skip(1).take_while(|d| d.starts_with(root))).collect();
    for f in dirs.iter().map(|d| d.join("composer.json")) {
        if let Ok(text) = std::fs::read_to_string(&f) {
            add(&f, &text, in_composer(&f, &text, moves));
        }
    }
    all
}

fn php_files(at: &Path, found: &mut BTreeSet<PathBuf>) {
    for e in std::fs::read_dir(at).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() && !name.starts_with('.') && !matches!(name.as_str(), "vendor" | "node_modules") {
            php_files(&e.path(), found);
        } else if kind.is_file() && [".php", ".phtml", ".inc", ".module", ".install", ".theme", ".profile", ".engine", ".phpt"].iter().any(|x| name.ends_with(x)) || name == "artisan" {
            found.insert(e.path());
        }
    }
}

/// Without `.` and `..`.
fn plain(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => drop(out.pop()),
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// `/../lib/a.php`, from one folder to a path.
fn way(from: &Path, to: &Path) -> String {
    let same = from.components().zip(to.components()).take_while(|(a, b)| a == b).count();
    let up = from.components().skip(same).map(|_| "..".to_string());
    let down = to.components().skip(same).map(|c| c.as_os_str().to_string_lossy().into_owned());
    up.chain(down).map(|s| format!("/{s}")).collect()
}

fn in_code(file: &Path, text: &str, root: &Path, moves: &Moves) -> Vec<Change> {
    let arena = LocalArena::new();
    let source = File::ephemeral(Cow::Borrowed(b"file.php"), Cow::Owned(text.as_bytes().to_vec()));
    let program = parse_file(&arena, &source);
    let now = moves.of(file);
    let (Some(old), Some(new)) = (file.parent(), now.parent()) else { return Vec::new() };
    let mut p = Paths { text, old, new, root, moves, found: Vec::new() };
    p.walk_program(program, &mut ());
    p.found
}

struct Paths<'a> {
    text: &'a str,
    /// The folder of the file, before and after.
    old: &'a Path,
    new: &'a Path,
    root: &'a Path,
    moves: &'a Moves,
    found: Vec<Change>,
}

/// How many folders above the file's own an expression such as `dirname(__DIR__, 2)` stands for.
fn above(e: &Expression) -> Option<usize> {
    match e {
        Expression::Parenthesized(p) => above(p.expression),
        Expression::MagicConstant(MagicConstant::Directory(_)) => Some(0),
        Expression::Call(Call::Function(c)) => {
            let Expression::Identifier(i) = c.function else { return None };
            let args: Vec<_> = c.argument_list.arguments.iter().map(|a| a.value()).collect();
            if !i.last_segment().eq_ignore_ascii_case(b"dirname") {
                return None;
            }
            let levels = match args[..] {
                [_] => 1,
                [_, Expression::Literal(literal::Literal::Integer(n))] => n.value.filter(|n| *n > 0)? as usize,
                _ => return None,
            };
            match args[0] {
                Expression::MagicConstant(MagicConstant::File(_)) => Some(levels - 1),
                inner => Some(above(inner)? + levels),
            }
        }
        _ => None,
    }
}

impl Paths<'_> {
    fn quoted(&self, literal: Span, path: &str) -> String {
        // In double quotes a `$` or `\` would mean more.
        if self.text[literal.start.offset as usize..].starts_with('"') && !path.contains(['\\', '"', '$']) {
            return format!("\"{path}\"");
        }
        format!("'{}'", path.replace('\\', "\\\\").replace('\'', "\\'"))
    }

    fn change(&mut self, at: Span, to: String) {
        self.found.push((at.start.offset as usize, at.end.offset as usize, to));
    }

    /// An expression for a folder, alone or before something that is not known.
    fn folder(&mut self, e: Span, up: usize) {
        let Some(old) = self.old.ancestors().nth(up) else { return };
        let target = self.moves.of(old);
        if self.new.ancestors().nth(up) == Some(&target) {
            return;
        }
        let to = match self.new.ancestors().position(|a| a == target) {
            Some(0) => "__DIR__".into(),
            Some(1) => "dirname(__DIR__)".into(),
            Some(n) => format!("dirname(__DIR__, {n})"),
            None => format!("__DIR__ . '{}'", way(self.new, &target).replace('\'', "\\'")),
        };
        self.change(e, to);
    }

    /// `__DIR__ . '/lib/a.php'`; false for any other expression.
    fn joined(&mut self, b: &Binary) -> bool {
        let (BinaryOperator::StringConcat(_), Some(up), Expression::Literal(literal::Literal::String(s))) = (&b.operator, above(b.lhs), b.rhs) else { return false };
        let Some(path) = s.value.and_then(|v| std::str::from_utf8(v).ok()).filter(|p| p.starts_with('/')) else { return false };
        let Some(old) = self.old.ancestors().nth(up) else { return false };
        let target = self.moves.of(&plain(&old.join(&path[1..])));
        let end = if path.ends_with('/') { "/" } else { "" };
        match self.new.ancestors().nth(up) {
            Some(base) if plain(&base.join(&path[1..])) == target => {}
            Some(base) => self.change(s.span, self.quoted(s.span, &format!("{}{end}", way(base, &target)))),
            None => self.change(b.span(), format!("__DIR__ . {}", self.quoted(s.span, &format!("{}{end}", way(self.new, &target))))),
        }
        true
    }

    /// `require 'inc/a.php'`, which PHP looks for in the folder of the file or in the one it was started in.
    fn include(&mut self, e: &Expression) {
        let e = match e {
            Expression::Parenthesized(p) => p.expression,
            e => e,
        };
        let Expression::Literal(literal::Literal::String(s)) = e else { return };
        let Some(path) = s.value.and_then(|v| std::str::from_utf8(v).ok()).filter(|p| !p.starts_with('/') && !p.is_empty()) else { return };
        let beside = plain(&self.old.join(path));
        if !path.starts_with('.') && beside.is_file() {
            let target = self.moves.of(&beside);
            if plain(&self.new.join(path)) != target {
                let to = format!("__DIR__ . {}", self.quoted(s.span, &way(self.new, &target)));
                self.change(s.span, to);
            }
            return;
        }
        let from_root = plain(&self.root.join(path));
        let target = self.moves.of(&from_root);
        if from_root.is_file() && target != from_root {
            let dot = if path.starts_with("./") { "./" } else { "" };
            let to = format!("{dot}{}", way(self.root, &target).trim_start_matches('/'));
            self.change(s.span, self.quoted(s.span, &to));
        }
    }
}

impl<'arena> MutWalker<'arena, 'arena, ()> for Paths<'_> {
    fn walk_binary(&mut self, b: &'arena Binary<'arena>, c: &mut ()) {
        // The walker would not tell of the ones on the left.
        let mut b = b;
        while !self.joined(b) {
            self.walk_expression(b.rhs, c);
            let Expression::Binary(left) = b.lhs else { return self.walk_expression(b.lhs, c) };
            b = left;
        }
    }

    fn walk_expression(&mut self, e: &'arena Expression<'arena>, c: &mut ()) {
        match above(e) {
            Some(up) => self.folder(e.span(), up),
            None => walk_expression_mut(self, e, c),
        }
    }

    fn walk_construct(&mut self, k: &'arena Construct<'arena>, c: &mut ()) {
        match k {
            Construct::Include(i) => self.include(i.value),
            Construct::IncludeOnce(i) => self.include(i.value),
            Construct::Require(i) => self.include(i.value),
            Construct::RequireOnce(i) => self.include(i.value),
            _ => {}
        }
        walk_construct_mut(self, k, c);
    }
}

/// Paths of `autoload` and `bin`.
fn in_composer(file: &Path, text: &str, moves: &Moves) -> Vec<Change> {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else { return Vec::new() };
    let Some(dir) = file.parent() else { return Vec::new() };
    let mut paths = BTreeSet::new();
    fn collect(v: &serde_json::Value, into: &mut BTreeSet<String>) {
        match v {
            serde_json::Value::String(s) => drop(into.insert(s.clone())),
            serde_json::Value::Array(a) => a.iter().for_each(|v| collect(v, into)),
            serde_json::Value::Object(o) => o.values().for_each(|v| collect(v, into)),
            _ => {}
        }
    }
    ["autoload", "autoload-dev", "bin"].iter().for_each(|k| collect(&json[*k], &mut paths));
    let mut found: Vec<Change> = Vec::new();
    for path in paths {
        let old = plain(&dir.join(&path));
        let new = moves.of(&old);
        if path.is_empty() || new == old {
            continue;
        }
        let end = if path.ends_with('/') { "/" } else { "" };
        let to = format!("\"{}{end}\"", way(dir, &new).trim_start_matches('/'));
        for was in [format!("\"{path}\""), format!("\"{}\"", path.replace('/', "\\/"))] {
            for (at, _) in text.match_indices(&was) {
                // Not where it is a name.
                if !text[at + was.len()..].trim_start().starts_with(':') && !found.iter().any(|(f, ..)| *f == at) {
                    found.push((at, at + was.len(), to.clone()));
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code of a file in `/p`, after some moves.
    fn moved(file: &str, code: &str, moves: &[(&str, &str)]) -> String {
        let at = |p: &str| Path::new("/p").join(p);
        let moves = Moves(moves.iter().map(|(a, b)| (at(a), at(b))).collect());
        let mut text = format!("<?php {code}");
        let mut found = in_code(&at(file), &text, Path::new("/p"), &moves);
        found.sort();
        for (from, to, new) in found.into_iter().rev() {
            text.replace_range(from..to, &new);
        }
        text["<?php ".len()..].to_string()
    }

    #[test]
    fn paths_lead_to_the_same_files() {
        let lib = [("lib", "src/lib")];
        for (file, code, moves, wanted) in [
            // Another file moves.
            ("index.php", "require __DIR__ . '/lib/a.php';", &lib, "require __DIR__ . '/src/lib/a.php';"),
            ("index.php", "require(__DIR__ . \"/lib/a.php\");", &lib, "require(__DIR__ . \"/src/lib/a.php\");"),
            ("web/index.php", "f(dirname(__DIR__) . '/lib/' . $x);", &lib, "f(dirname(__DIR__) . '/src/lib/' . $x);"),
            ("web/index.php", "f(dirname(__FILE__, 2) . '/lib/a.php');", &lib, "f(dirname(__FILE__, 2) . '/src/lib/a.php');"),
            ("index.php", "f(__DIR__ . '/library/a.php');", &lib, "f(__DIR__ . '/library/a.php');"),
            // The file itself does.
            ("lib/a.php", "f(__DIR__, __DIR__ . '/b.php');", &lib, "f(__DIR__, __DIR__ . '/b.php');"),
            ("lib/a.php", "f(__DIR__ . '/../x.php');", &lib, "f(__DIR__ . '/../../x.php');"),
            ("lib/a.php", "f(dirname(__DIR__));", &lib, "f(dirname(__DIR__, 2));"),
            ("lib/a.php", "f(dirname(__DIR__) . \"/$x\");", &lib, "f(dirname(__DIR__, 2) . \"/$x\");"),
            ("lib/a.php", "f(__DIR__ . \"/$x\");", &[("lib/a.php", "a.php")], "f(__DIR__ . '/lib' . \"/$x\");"),
            ("lib/a.php", "f(dirname(__DIR__));", &[("lib/a.php", "a.php")], "f(__DIR__);"),
            ("lib/a.php", "f(__FILE__);", &[("lib/a.php", "a.php")], "f(__FILE__);"),
        ] {
            assert_eq!(moved(file, code, moves), wanted);
        }
    }

    #[test]
    fn composer_json_follows() {
        let text = r#"{"autoload": {"psr-4": {"App\\": "src/"}, "files": ["src/f.php", "other.php"]}, "extra": {"src/": 1}}"#;
        let moves = Moves(vec![("/p/src".into(), "/p/lib".into())]);
        let new: Vec<_> = in_composer(Path::new("/p/composer.json"), text, &moves).into_iter().map(|c| c.2).collect();
        assert_eq!(new, ["\"lib/\"", "\"lib/f.php\""]);
    }
}
