//! Members of values whose type TypeScript doesn't know, as in most plain JavaScript: `app.use = ..`
//! in one file and `app.use(..)` in another, where nothing says that both are the same `app`. They
//! are matched by name, without those that are known to be something else.

use crate::commonjs::{definitions, is_js, same};
use crate::{Answer, Engine, text};
use crate::refactor::{node_at, with_file};
use oxc_allocator::Allocator;
use oxc_ast::ast::{AssignmentExpression, AssignmentTarget, BindingProperty, Expression, ObjectMethodProperty, ObjectProperty, PropertyKey, StaticMemberExpression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};
use oxc_syntax::operator::AssignmentOperator;
use serde_json::{Value, json};
use tsrs_ast::Kind;

#[derive(Default)]
struct Members<'n> {
    name: &'n str,
    /// Where each is, and whether it gets its value there.
    found: Vec<(usize, bool)>,
}

impl Members<'_> {
    fn add(&mut self, span: Span, declares: bool) {
        let at = span.start as usize;
        if !self.found.iter().any(|f| f.0 == at) {
            self.found.push((at, declares));
        }
    }

    fn key(&mut self, key: &PropertyKey, declares: bool) {
        if let PropertyKey::StaticIdentifier(k) = key
            && k.name == self.name
        {
            self.add(k.span, declares);
        }
    }
}

fn is_function(e: &Expression) -> bool {
    matches!(e.get_inner_expression(), Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_) | Expression::ClassExpression(_))
}

impl<'a> Visit<'a> for Members<'_> {
    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        if a.operator == AssignmentOperator::Assign
            && let AssignmentTarget::StaticMemberExpression(m) = &a.left
            && m.property.name == self.name
        {
            self.add(m.property.span, true);
        }
        walk::walk_assignment_expression(self, a);
    }

    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        if m.property.name == self.name {
            self.add(m.property.span, false);
        }
        walk::walk_static_member_expression(self, m);
    }

    fn visit_object_property(&mut self, p: &ObjectProperty<'a>) {
        // Other values are mostly options of some call.
        if is_function(&p.value) {
            self.key(&p.key, true);
        }
        walk::walk_object_property(self, p);
    }

    fn visit_object_method_property(&mut self, m: &ObjectMethodProperty<'a>) {
        self.key(&m.key, true);
        walk::walk_object_method_property(self, m);
    }

    fn visit_binding_property(&mut self, b: &BindingProperty<'a>) {
        self.key(&b.key, false);
        walk::walk_binding_property(self, b);
    }
}

fn source_type(uri: &str, source: &str) -> SourceType {
    if crate::flow::is_translated(source) {
        SourceType::tsx()
    } else {
        SourceType::from_path(uri).unwrap_or_else(|_| SourceType::cjs()).with_jsx(true)
    }
}

/// The members called `name` in a file, in order, and whether each gets its value there.
fn members(uri: &str, source: &str, name: &str) -> Vec<(usize, bool)> {
    let kind = source_type(uri, source);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, kind).parse();
    let mut found = Members { name, found: Vec::new() };
    found.visit_program(&parsed.program);
    found.found.sort_unstable();
    found.found
}

struct Pairs<'n> {
    name: Option<&'n str>,
    found: Vec<(usize, usize)>,
}

impl<'a> Visit<'a> for Pairs<'_> {
    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        if let (AssignmentTarget::StaticMemberExpression(m), Expression::FunctionExpression(f)) = (&a.left, &a.right)
            && let Some(id) = f.id.as_ref().filter(|i| i.name == m.property.name && self.name.is_none_or(|n| n == i.name))
        {
            self.found.push((m.property.span.start as usize, id.span.start as usize));
        }
        walk::walk_assignment_expression(self, a);
    }
}

/// In `app.use = function use() {}` the two names mean one thing. Where both are, for all such
/// functions or those called `name`.
pub fn pairs(uri: &str, source: &str, name: Option<&str>) -> Vec<(usize, usize)> {
    let kind = source_type(uri, source);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, kind).parse();
    let mut pairs = Pairs { name, found: Vec::new() };
    pairs.visit_program(&parsed.program);
    pairs.found
}

/// From the name of such a function to that of the member.
pub fn canonical(e: &Engine, p: &Value) -> Option<Value> {
    let uri = p["textDocument"]["uri"].as_str().filter(|u| is_js(u))?;
    let source = e.text(uri)?;
    let at = text::offset(&source, &p["position"]);
    let word = text::word_at(&source, at);
    let (left, _) = pairs(uri, &source, Some(word)).into_iter().find(|(_, name)| (*name..=name + word.len()).contains(&at))?;
    let mut p = p.clone();
    p["position"] = text::position(&source, left);
    Some(p)
}

/// Every member that can be the one at a position, as locations and whether each gets its value
/// there. Empty unless its type is unknown.
fn alike(e: &Engine, p: &Value) -> Result<Vec<(Value, bool)>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let Some(source) = e.text(uri).filter(|_| is_js(uri)) else { return Ok(Vec::new()) };
    let at = text::offset(&source, &p["position"]);
    let word = text::word_at(&source, at);
    if word.is_empty() || !members(uri, &source, word).iter().any(|(m, _)| (*m..=m + word.len()).contains(&at)) {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for file in e.files_mentioning(word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri).filter(|_| is_js(&uri)) else { continue };
        let found = members(&uri, &source, word);
        all.extend(found.iter().map(|(at, declares)| (json!({"uri": uri, "range": text::range(&source, *at, at + word.len())}), *declares)));
    }
    let given: Vec<Value> = all.iter().filter(|(_, declares)| *declares).map(|(l, _)| l.clone()).collect();
    let mut out = Vec::new();
    for (l, declares) in all {
        let known = definitions(e, l["uri"].as_str().unwrap_or(""), &l["range"]["start"])?;
        if known.is_empty() || known.iter().any(|k| given.iter().any(|g| same(g, k))) {
            out.push((l, declares));
        }
    }
    // One that is known to be something else is not among them.
    let here = |l: &Value| l["uri"] == p["textDocument"]["uri"] && text::offset(&source, &l["range"]["start"]) <= at && at <= text::offset(&source, &l["range"]["end"]);
    if !out.iter().any(|(l, _)| here(l)) {
        out.clear();
    }
    Ok(out)
}

/// Where the member at a position may get its value.
pub fn declarations(e: &Engine, p: &Value) -> Result<Vec<Value>, Value> {
    Ok(alike(e, p)?.into_iter().filter(|(_, declares)| *declares).map(|(l, _)| l).collect())
}

/// More uses of a name than this are not looked at: asking for the type of each takes too long.
const MOST: usize = 600;

/// The uses of a class's or a type's member that nothing ties to it, because the type of the value
/// before the dot is not known.
fn unsure(e: &Engine, p: &Value) -> Result<Vec<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let mut word = String::new();
    let is_member = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = node_at(f, &(at..at)).filter(|n| matches!(n.kind(), Kind::Identifier))?;
        word = n.text().to_string();
        let of = n.parent().filter(|of| of.name() == Some(n))?;
        let kinds = [Kind::MethodDeclaration, Kind::PropertyDeclaration, Kind::GetAccessor, Kind::SetAccessor, Kind::MethodSignature, Kind::PropertySignature, Kind::PropertyAccessExpression];
        kinds.contains(&of.kind()).then_some(())
    })?;
    if is_member.is_none() {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for file in e.files_mentioning(&word) {
        let uri = text::uri(&file);
        let Some(source) = e.text(&uri) else { continue };
        let found = members(&uri, &source, &word);
        all.extend(found.iter().map(|(at, _)| json!({"uri": uri, "range": text::range(&source, *at, at + word.len())})));
        if all.len() > MOST {
            return Ok(Vec::new());
        }
    }
    let mut out = Vec::new();
    for l in all {
        if definitions(e, l["uri"].as_str().unwrap_or(""), &l["range"]["start"])?.is_empty() {
            out.push(l);
        }
    }
    Ok(out)
}

/// Where the first few of some places are, for a note.
fn some_of(e: &Engine, places: &[Value]) -> String {
    let shown: Vec<String> = places.iter().take(5).map(|l| {
        let path = text::path_of(l["uri"].as_str().unwrap_or("")).unwrap_or_default();
        let path = path.strip_prefix(e.root()).unwrap_or(&path);
        format!("{}:{}", path.display(), l["range"]["start"]["line"].as_u64().unwrap_or(0) + 1)
    }).collect();
    format!("{}{}", shown.join(", "), if places.len() > shown.len() { ", .." } else { "" })
}

/// Adds to the usages that TypeScript finds.
pub fn usages(e: &Engine, p: &Value, found: &mut Vec<Value>) -> Result<(), Value> {
    let with_declarations = p["context"]["includeDeclaration"] == true;
    let all = alike(e, p)?;
    let nothing = found.iter().all(|f| all.iter().any(|(l, declares)| *declares && same(l, f)));
    let more = all.into_iter().filter(|(_, declares)| with_declarations || !declares).map(|(l, _)| l);
    let more: Vec<Value> = more.filter(|l| !found.iter().any(|f| same(f, l))).collect();
    if more.is_empty() {
        let mut more = unsure(e, p)?;
        more.retain(|l| !found.iter().any(|f| same(f, l)));
        if !more.is_empty() {
            let one = if more.len() == 1 { "1 more place has".to_owned() } else { format!("{} more places have", more.len()) };
            e.note(&format!("{one} this name on a value whose type is not known: {}", some_of(e, &more)));
        }
        return Ok(());
    }
    if nothing {
        e.note("matched by name, since the types of these values are not known");
        found.extend(more);
    } else {
        let word = more[0]["uri"].as_str().and_then(|u| e.text(u)).map_or_else(String::new, |t| text::word_at(&t, text::offset(&t, &more[0]["range"]["start"])).to_owned());
        let one = if more.len() == 1 { "1 more place uses".to_owned() } else { format!("{} more places use", more.len()) };
        e.note(&format!("{one} `.{word}` on values whose type is not known; they are not shown"));
    }
    Ok(())
}

/// Why a member can't be renamed, when that is because its type is not known.
pub fn no_rename(e: &Engine, p: &Value) -> Option<Value> {
    let n = alike(e, p).ok()?.len();
    (n > 0).then(|| crate::failure(format!("nothing tells which of the {n} places with this name mean the same, since the types of these values are not known; `semadex refs` shows them")))
}

/// Says that a rename leaves out what may have to change with it.
pub fn left_alone(e: &Engine, p: &Value, edited: &[Value]) -> Result<(), Value> {
    let left = |l: &Value| !edited.iter().any(|k| same(k, l));
    let more = alike(e, p)?.into_iter().filter(|(l, _)| left(l)).count();
    if more > 0 {
        e.note(&format!("{more} more uses of this name, on values whose type is not known, stay as they are; `semadex refs` shows them"));
        return Ok(());
    }
    let mut more = unsure(e, p)?;
    more.retain(left);
    if !more.is_empty() {
        e.note(&format!("{} on a value whose type is not known stay as they are: {}", if more.len() == 1 { "1 more use of this name".to_owned() } else { format!("{} more uses of this name", more.len()) }, some_of(e, &more)));
    }
    Ok(())
}

/// The variable of `const { a } = value` where the type of `value` has no `a`: tsrs looks for the property.
fn own_declaration(e: &Engine, p: &Value) -> Result<Option<Value>, Value> {
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let found = with_file(e, uri, |f| {
        let at = text::offset(f.text, &p["position"]);
        let n = node_at(f, &(at..at)).filter(|n| n.kind() == Kind::Identifier)?;
        let binding = n.parent().filter(|b| b.kind() == Kind::BindingElement && b.name() == Some(n))?;
        let start = f.start(binding.name()?);
        Some(text::range(f.text, start, start + n.text().len()))
    })?;
    Ok(found.map(|range| json!([{"uri": uri, "range": range}])))
}

pub fn definition(e: &Engine, p: &Value) -> Answer {
    let known = e.ask("textDocument/definition", p.clone())?;
    if !(known.is_null() || known.as_array().is_some_and(Vec::is_empty)) {
        return Ok(known);
    }
    if let Some(own) = own_declaration(e, p)? {
        return Ok(own);
    }
    if !p["textDocument"]["uri"].as_str().is_some_and(crate::commonjs::is_js) {
        return Ok(known);
    }
    let found = declarations(e, p)?;
    if !found.is_empty() {
        e.note("matched by name, since the type of this value is not known");
    }
    Ok(json!(found))
}

/// tsrs shows nothing but `any` for `app.use = function use(fn) {}` and its uses.
pub fn hover(e: &Engine, p: &Value) -> Answer {
    let p = &canonical(e, p).unwrap_or_else(|| p.clone());
    let mut known = e.ask("textDocument/hover", p.clone())?;
    let uri = p["textDocument"]["uri"].as_str().unwrap_or("");
    let mut given = definitions(e, uri, &p["position"])?;
    if given.is_empty() {
        given = declarations(e, p)?;
    }
    let Some((name, head, comment)) = given.iter().find_map(|l| function_at(e, l)) else { return Ok(known) };
    let shown = known["contents"]["value"].as_str().unwrap_or("").to_owned();
    let said = comment.lines().next().is_some_and(|l| !l.is_empty() && shown.contains(l));
    let signature = if shown.contains('(') { shown } else { format!("```typescript\nfunction {name}{head}\n```") };
    let value = if said || comment.is_empty() { signature } else { format!("{}\n\n{comment}", signature.trim_end()) };
    if known.is_null() {
        known = json!({});
    }
    known["contents"] = json!({"kind": "markdown", "value": value});
    Ok(known)
}

struct Function {
    member: usize,
    found: Option<(String, Span, Span)>,
}

impl<'a> Visit<'a> for Function {
    fn visit_assignment_expression(&mut self, a: &AssignmentExpression<'a>) {
        if let AssignmentTarget::StaticMemberExpression(m) = &a.left
            && m.property.span.start as usize == self.member
        {
            let head = match &a.right {
                Expression::FunctionExpression(f) => Some(f.params.span),
                Expression::ArrowFunctionExpression(f) => Some(f.params.span),
                _ => None,
            };
            self.found = head.map(|h| (m.property.name.to_string(), h, a.span));
        }
        walk::walk_assignment_expression(self, a);
    }
}

/// The name, the parameters and the comment of a function that is given to the member at a location.
fn function_at(e: &Engine, l: &Value) -> Option<(String, String, String)> {
    let uri = l["uri"].as_str().filter(|u| is_js(u))?;
    let source = e.text(uri)?;
    let kind = source_type(uri, &source);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &source, kind).parse();
    let mut function = Function { member: text::offset(&source, &l["range"]["start"]), found: None };
    function.visit_program(&parsed.program);
    let (name, head, whole) = function.found?;
    let head = head.source_text(&source).split_whitespace().collect::<Vec<_>>().join(" ");
    let head = if head.starts_with('(') { head } else { format!("({head})") };
    Some((name, head, comment_before(&source, whole.start as usize)))
}

/// The text of the JSDoc comment that ends right before `at`.
pub fn comment_before(source: &str, at: usize) -> String {
    let before = source[..at].trim_end();
    let Some(inside) = before.strip_suffix("*/").and_then(|b| b.rfind("/**").map(|i| &b[i + 3..])) else { return String::new() };
    let lines = inside.lines().map(|l| {
        let l = l.trim_start();
        l.strip_prefix("* ").or_else(|| l.strip_prefix('*')).unwrap_or(l).trim_end()
    });
    lines.collect::<Vec<_>>().join("\n").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_function_can_have_the_name_of_its_member() {
        let s = "a.use = function use() {}; a.get = function other() {}; a.b = function b() {}";
        assert_eq!(pairs("x.js", s, None), [(2, 17), (s.find("b =").unwrap(), s.find("b()").unwrap())]);
        assert_eq!(pairs("x.js", s, Some("use")), [(2, 17)]);
    }

    #[test]
    fn comments_lose_their_stars() {
        let s = "/** no */ x;\n/**\n * Adds `fn`.\n *\n *   code\n */\n\na.use";
        assert_eq!(comment_before(s, s.find("a.use").unwrap()), "Adds `fn`.\n\n  code");
        assert_eq!(comment_before(s, s.find("x;").unwrap()), "no");
        assert_eq!(comment_before(s, 0), "");
    }

    #[test]
    fn members_are_told_from_other_names() {
        let s = "a.use = f; use(); b.use(); a.use += 1; x({ use: 1 }); y = { use() {} }; const { use } = a; c['use'];";
        let at = |n: &str| s.find(n).unwrap();
        assert_eq!(members("x.js", s, "use"), [(2, true), (at("b.use") + 2, false), (at("a.use +") + 2, false), (at("use() {}"), true), (at("use } ="), false)]);
    }
}
