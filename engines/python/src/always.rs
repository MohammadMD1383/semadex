//! Values written into the code that Python refuses each time: `re.compile("(")`, `{[1]: 2}`, `int("a")`.

use crate::certain;
use crate::regex::{self, Dialect, Groups};
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal, walk_body};
use ruff_python_ast::{AnyNodeRef, Expr, ExprCall};
use ruff_text_size::{Ranged, TextRange};
use ty_project::{ProjectDatabase, SemanticDb as _};
use ty_python_semantic::SemanticModel;
use ty_python_semantic::types::certainty;

/// The place, the name of the rule and what is wrong.
type Finding = (TextRange, &'static str, String);

pub fn fails(db: &ProjectDatabase, file: File) -> Vec<Finding> {
    let program = db.program_file(file);
    let parsed = parsed_module(db, program.python_file(db)).load(db);
    let version = program.resolver_environment(db).python_version(db).minor;
    let mut v = Values { model: &SemanticModel::new(db, program), source: source_text(db, file).as_str().to_string(), version, found: Vec::new() };
    walk_body(&mut v, &parsed.syntax().body);
    v.found.retain(|(range, ..)| certain::is_to_work(db, file, *range));
    v.found
}

struct Values<'a> {
    model: &'a SemanticModel<'a>,
    source: String,
    version: u8,
    found: Vec<Finding>,
}

impl<'a> SourceOrderVisitor<'a> for Values<'_> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        match node {
            AnyNodeRef::ExprCall(c) => self.call(c),
            AnyNodeRef::ExprDict(d) => d.items.iter().filter_map(|i| i.key.as_ref()).for_each(|k| self.key(k, "a key of a dict")),
            AnyNodeRef::ExprSet(s) => s.elts.iter().for_each(|e| self.key(e, "in a set")),
            _ => {}
        }
        TraversalSignal::Traverse
    }
}

impl Values<'_> {
    fn key(&mut self, e: &Expr, place: &str) {
        if let Some(kind) = unhashable(e) {
            self.found.push((e.range(), "unhashable", format!("A {kind} can't be {place}, as it can change")));
        }
    }

    fn call(&mut self, c: &ExprCall) {
        let name = match &*c.func {
            Expr::Name(n) => n.id.as_str(),
            Expr::Attribute(a) => a.attr.as_str(),
            _ => return,
        };
        let Some(first) = c.arguments.args.first() else { return };
        let is_text = matches!(first, Expr::StringLiteral(_) | Expr::BytesLiteral(_));
        if !is_text && !(name == "hash" && unhashable(first).is_some()) {
            return;
        }
        // `from re import compile as pattern`.
        let of_name = || certainty::standard(self.model, &c.func).map(|(_, n)| n.as_str());
        let name = if c.func.is_name_expr() && name != "hash" { of_name().unwrap_or(name) } else { name };
        // Where it gets its flags.
        let flags_at = match name {
            "compile" => 1,
            "match" | "search" | "fullmatch" | "findall" | "finditer" => 2,
            "split" => 3,
            "sub" | "subn" => 4,
            "int" | "float" | "hash" => 0,
            _ => return,
        };
        match certainty::standard(self.model, &c.func) {
            Some(("re", _)) if flags_at > 0 => self.pattern(c, first, name, flags_at),
            Some(("builtins", _)) if name == "hash" => self.key(first, "hashed"),
            Some(("builtins", of)) if flags_at == 0 && c.arguments.len() == 1 => {
                if let Expr::StringLiteral(s) = first
                    && !is_number(s.value.to_str(), of == "float")
                {
                    let kind = if of == "float" { "number" } else { "whole number" };
                    self.found.push((first.range(), "invalid-number", format!("`{of}` can't read this text as a {kind}")));
                }
            }
            _ => {}
        }
    }

    fn pattern(&mut self, c: &ExprCall, first: &Expr, name: &str, flags_at: usize) {
        let Some((pattern, is_bytes)) = text_of(first) else { return };
        let flags = c.arguments.args.get(flags_at).or_else(|| c.arguments.keywords.iter().find(|k| k.arg.as_ref().is_some_and(|a| a == "flags")).map(|k| &k.value));
        // `*args`: anything.
        if c.arguments.args.iter().any(Expr::is_starred_expr) || c.arguments.keywords.iter().any(|k| k.arg.is_none()) {
            return;
        }
        let flags = flags.map(|f| &self.source[f.range()]);
        let named = |names: &[&str]| flags.is_some_and(|f| f.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| names.contains(&w)));
        let are_known = flags.is_none_or(|f| f.split('|').all(|f| f.trim().trim_matches(['(', ')']).starts_with("re.")));
        let verbose: &[bool] = if !are_known { &[false, true] } else if named(&["VERBOSE", "X"]) { &[true] } else { &[false] };
        // What one version reads isn't wrong everywhere.
        let all: Vec<Result<Groups, String>> = verbose.iter().flat_map(|is_verbose| [self.version, 14].map(|version| regex::read(&pattern, Dialect { is_bytes, is_verbose: *is_verbose, version }))).collect();
        match all.iter().find_map(|r| r.as_ref().ok()) {
            None => {
                if let Some(Err(why)) = all.into_iter().next() {
                    self.found.push((first.range(), "invalid-regex", format!("`re` can't read this pattern: {why}")));
                }
            }
            Some(groups) if matches!(name, "sub" | "subn") => {
                let Some(second) = c.arguments.args.get(1) else { return };
                if let Some((template, _)) = text_of(second)
                    && let Err(why) = regex::read_replacement(&template, groups)
                {
                    self.found.push((second.range(), "invalid-regex", format!("`re.{name}` can't read this replacement: {why}")));
                }
            }
            Some(_) => {}
        }
    }
}

/// A text, or bytes with a character for each.
fn text_of(e: &Expr) -> Option<(String, bool)> {
    match e {
        Expr::StringLiteral(s) => Some((s.value.to_str().to_string(), false)),
        Expr::BytesLiteral(b) => Some((b.value.bytes().map(char::from).collect(), true)),
        _ => None,
    }
}

/// What kind of value that can't be hashed is written there, itself or in a tuple.
fn unhashable(e: &Expr) -> Option<&'static str> {
    match e {
        Expr::List(_) | Expr::ListComp(_) => Some("list"),
        Expr::Dict(_) | Expr::DictComp(_) => Some("dict"),
        Expr::Set(_) | Expr::SetComp(_) => Some("set"),
        Expr::Tuple(t) => t.elts.iter().find_map(unhashable).map(|_| "tuple with such a value in it"),
        _ => None,
    }
}

/// Whether `int` or `float` reads it. Digits of other scripts are digits too.
fn is_number(text: &str, is_float: bool) -> bool {
    let t = text.trim().to_lowercase();
    if !t.is_ascii() {
        return true;
    }
    let is_apart = |(at, _): (usize, &str)| {
        let digit = |c: Option<&u8>| c.is_some_and(u8::is_ascii_digit);
        at > 0 && digit(t.as_bytes().get(at - 1)) && digit(t.as_bytes().get(at + 1))
    };
    let plain = t.replace('_', "");
    let digits = plain.strip_prefix(['+', '-']).unwrap_or(&plain);
    let is_whole = !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit());
    t.match_indices('_').all(is_apart) && (is_whole || is_float && plain.parse::<f64>().is_ok())
}
