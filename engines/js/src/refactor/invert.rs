//! Invert boolean: a variable, member or function gets the opposite meaning, with another name, and
//! everybody who sets or reads it the opposite value.

use super::extract::named;
use super::project::{Changed, Usages, edited, name_at, place};
use super::{Edit, File, Refactoring, Refusal, bytes, is_identifier, scope, with_file};
use crate::{Engine, failure, text};
use serde_json::Value;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, Node};
use tsrs_checker::{ContextFlags, TypeFlags};
use tsrs_core::P;

pub const ID: &str = "invert-boolean";

/// Words that already say the opposite of each other.
const PAIRS: [(&str, &str); 14] = [
    ("enabled", "disabled"),
    ("open", "closed"),
    ("visible", "hidden"),
    ("shown", "hidden"),
    ("active", "inactive"),
    ("valid", "invalid"),
    ("online", "offline"),
    ("public", "private"),
    ("allowed", "forbidden"),
    ("locked", "unlocked"),
    ("read", "unread"),
    ("found", "missing"),
    ("success", "failure"),
    ("known", "unknown"),
];

/// `disabled` for `enabled`, `isNotReady` for `isReady`.
fn opposite(name: &str) -> String {
    let start = name.trim_start_matches('_');
    let lead = &name[..name.len() - start.len()];
    let prefix = ["is", "has", "can", "should", "was", "are"].into_iter().find(|p| start.strip_prefix(p).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_uppercase()))).unwrap_or("");
    let rest = &start[prefix.len()..];
    let upper = |w: &str| format!("{}{}", w[..1].to_uppercase(), &w[1..]);
    let low = rest.to_ascii_lowercase();
    if let Some(w) = PAIRS.iter().find_map(|(a, b)| if low == *a { Some(b) } else if low == *b { Some(a) } else { None }) {
        return format!("{lead}{prefix}{}", if prefix.is_empty() { (*w).to_owned() } else { upper(w) });
    }
    if prefix.is_empty() {
        return start.strip_prefix("not").filter(|r| r.starts_with(|c: char| c.is_ascii_uppercase())).map_or_else(|| format!("{lead}not{}", upper(start)), |r| format!("{lead}{}{}", r[..1].to_lowercase(), &r[1..]));
    }
    match rest.strip_prefix("Not") {
        Some(r) if r.starts_with(|c: char| c.is_ascii_uppercase()) => format!("{lead}{prefix}{r}"),
        _ => format!("{lead}{prefix}Not{rest}"),
    }
}

/// The function whose results are meant, where the name is one of a function or a getter.
fn function(d: P<Node>) -> Option<P<Node>> {
    match d.kind() {
        Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::MethodSignature | Kind::GetAccessor => Some(d),
        Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertyAssignment => {
            d.initializer().map(ast::skip_parentheses).filter(|v| matches!(v.kind(), Kind::ArrowFunction | Kind::FunctionExpression))
        }
        _ => None,
    }
}

fn is_boolean(f: &mut File, d: P<Node>, n: P<Node>) -> bool {
    let t = match function(d).filter(|x| x.kind() != Kind::GetAccessor) {
        Some(function) => {
            let signature = f.checker.get_signature_from_declaration_exported(function);
            f.checker.get_return_type_of_signature_exported(signature)
        }
        None => f.checker.get_type_at_location(n),
    };
    t.flags().intersects(TypeFlags::BooleanLike)
}

pub fn offered(f: &mut File, range: &Range<usize>, name: Option<&str>) -> Option<Refactoring> {
    let n = name_at(f, range).filter(|n| matches!(n.kind(), Kind::Identifier | Kind::PrivateIdentifier))?;
    let d = n.parent()?;
    let kind = matches!(
        d.kind(),
        Kind::VariableDeclaration | Kind::PropertyDeclaration | Kind::PropertySignature | Kind::PropertyAssignment | Kind::FunctionDeclaration | Kind::MethodDeclaration | Kind::MethodSignature | Kind::GetAccessor
    );
    if !kind || !is_boolean(f, d, n) {
        return None;
    }
    let what = f.slice(n);
    let new = name.map_or_else(|| opposite(what.trim_start_matches('#')), str::to_owned);
    let outcome = if is_identifier(new.trim_start_matches('#')) { Ok(Vec::new()) } else { Err(format!("`{new}` can't be a name")) };
    Some(Refactoring { title: format!("Invert boolean '{what}'"), kind: "refactor.rewrite.invert", id: ID.into(), new_name: Some(new), outcome })
}

/// Changes in one file. A value that is turned twice stays as it is.
#[derive(Default)]
struct Turns {
    names: Vec<Edit>,
    turned: Vec<P<Node>>,
}

impl Turns {
    fn turn(&mut self, e: P<Node>) {
        let mut e = ast::skip_parentheses(e);
        while let Some(inner) = negated(e) {
            e = ast::skip_parentheses(inner);
        }
        match self.turned.iter().position(|t| *t == e) {
            Some(i) => _ = self.turned.swap_remove(i),
            None => self.turned.push(e),
        }
    }

    fn edits(self, f: &File) -> Vec<Edit> {
        let mut out = self.names;
        // Two edits at one place would have no order.
        let mut insert = |at: usize, text: &str, before: bool| {
            let same = out.iter_mut().find(|e| if before { e.at.start == at } else { e.at.end == at && !e.at.is_empty() });
            match same {
                Some(e) if before => e.text.insert_str(0, text),
                Some(e) => e.text.push_str(text),
                None => out.push(Edit { at: at..at, text: text.to_owned() }),
            }
        };
        let mut more = Vec::new();
        for e in self.turned {
            let mut outer = e;
            while let Some(p) = outer.parent().filter(|p| p.kind() == Kind::ParenthesizedExpression) {
                outer = p;
            }
            if let Some(not) = outer.parent().filter(|p| negated(*p).is_some()) {
                let start = f.start(not);
                more.push(Edit { at: start..f.start(outer), text: String::new() });
                continue;
            }
            match e.kind() {
                Kind::TrueKeyword => more.push(Edit { at: f.start(e)..f.end(e), text: "false".into() }),
                Kind::FalseKeyword => more.push(Edit { at: f.start(e)..f.end(e), text: "true".into() }),
                _ => {
                    if let Some((at, text)) = compared(f, e) {
                        more.push(Edit { at, text: text.into() });
                    } else if ast::get_expression_precedence(e) < ast::OperatorPrecedence::Unary && outer == e {
                        insert(f.start(e), "!(", true);
                        insert(f.end(e), ")", false);
                    } else {
                        let around = scope::needs_parentheses(outer, ast::OperatorPrecedence::Unary);
                        let mark = if around { "(!" } else { "!" };
                        insert(f.start(outer), &format!("{}{mark}", f.semicolon_before(outer, mark)), true);
                        if around {
                            insert(f.end(outer), ")", false);
                        }
                    }
                }
            }
        }
        out.extend(more);
        out
    }
}

/// The `a` of `!a`.
fn negated(e: P<Node>) -> Option<P<Node>> {
    (e.kind() == Kind::PrefixUnaryExpression && e.as_prefix_unary_expression().operator == Kind::ExclamationToken).then(|| e.as_prefix_unary_expression().operand)
}

/// The operator of `a === b` and its opposite. Those of `<` differ for NaN.
fn compared(f: &File, e: P<Node>) -> Option<(Range<usize>, &'static str)> {
    let token = (e.kind() == Kind::BinaryExpression).then(|| e.as_binary_expression().operator_token)?;
    let text = match token.kind() {
        Kind::EqualsEqualsEqualsToken => "!==",
        Kind::ExclamationEqualsEqualsToken => "===",
        Kind::EqualsEqualsToken => "!=",
        Kind::ExclamationEqualsToken => "==",
        _ => return None,
    };
    Some((f.start(token)..f.end(token), text))
}

/// What a function gives gets turned.
fn results(f: &File, function: P<Node>, out: &mut Turns) -> Result<(), Refusal> {
    let line = f.line(f.start(function));
    let is_async = function.modifiers().is_some_and(|m| m.nodes().iter().any(|m| m.kind() == Kind::AsyncKeyword));
    if is_async {
        return Err(format!("the function on line {line} is async"));
    }
    if function.type_node().is_some_and(|t| t.kind() == Kind::TypePredicate) {
        return Err(format!("the return type on line {line} says what a parameter is, which has no opposite"));
    }
    let Some(body) = function.body() else { return Ok(()) };
    if body.kind() != Kind::Block {
        out.turn(body);
        return Ok(());
    }
    let mut empty = None;
    scope::walk(body, &mut |n| {
        if n.kind() == Kind::ReturnStatement {
            match n.expression() {
                Some(e) => out.turn(e),
                None => empty = Some(f.line(f.start(n))),
            }
        }
        !ast::is_function_like(n) && !ast::is_class_like(n)
    });
    empty.map_or(Ok(()), |l| Err(format!("line {l} returns nothing")))
}

/// Whether code that is not among the usages reads this property of an object by its name.
fn is_read_elsewhere(f: &mut File, property: P<Node>, name: &str, usages: &Usages) -> bool {
    let Some(object) = property.parent() else { return false };
    let wanted = f.checker.get_contextual_type_exported(object, ContextFlags::None).filter(|t| !t.flags().intersects(TypeFlags::AnyOrUnknown));
    let Some(t) = wanted else {
        let mut outer = object;
        while let Some(p) = outer.parent().filter(|p| {
            matches!(p.kind(), Kind::PropertyAssignment | Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression | Kind::ParenthesizedExpression | Kind::ConditionalExpression)
        }) {
            outer = p;
        }
        return outer.parent().is_some_and(|c| matches!(c.kind(), Kind::CallExpression | Kind::NewExpression) && c.expression() != Some(outer));
    };
    let all = if t.flags().intersects(TypeFlags::Union) { t.types().to_vec() } else { vec![t] };
    let known = |d: P<Node>| {
        let (Some(file), Some(n)) = (ast::get_source_file_of_node(d), d.name()) else { return false };
        let uri = text::uri(std::path::Path::new(file.file_name()));
        let start = text::position(file.text(), super::offset(n.end()) - n.text().len());
        usages.files.iter().any(|(u, places)| *u == uri && places.iter().any(|p| p["start"] == start))
    };
    // `Record<"open", boolean>` declares it nowhere.
    let declared: Vec<Vec<P<Node>>> = all.into_iter().filter_map(|t| f.checker.get_property_of_type_exported(t, name)).map(|p| p.declarations().to_vec()).collect();
    declared.is_empty() || declared.iter().any(|all| all.is_empty() || !all.iter().all(|d| known(*d)))
}

/// Everything about one mention of the name.
fn mention(e: &Engine, f: &mut File, n: P<Node>, of: &Target, usages: &Usages, out: &mut Turns) -> Result<(), Refusal> {
    let Target { new, member, called } = of;
    let Some(p) = n.parent() else { return Ok(()) };
    if n.kind() == Kind::StringLiteral {
        return Err(format!("{} names it in a text", place(e, f, n)));
    }
    if *member && matches!(p.kind(), Kind::PropertyAssignment | Kind::ShorthandPropertyAssignment) && is_read_elsewhere(f, p, n.text(), usages) {
        return Err(format!("{} hands it to code that reads it by its name, and that isn't known here", place(e, f, n)));
    }
    let here = || place(e, f, n);
    let rename = |text: &str| Edit { at: f.start(n)..f.end(n), text: text.to_owned() };
    match p.kind() {
        Kind::ImportSpecifier | Kind::ExportSpecifier => {
            if f.slice(p).contains(" as ") {
                return Err(format!("{} gives it another name", here()));
            }
            out.names.push(rename(new));
            return Ok(());
        }
        Kind::ShorthandPropertyAssignment => {
            // `{ open }` sets the member from a variable, or some other member from ours.
            let text = if *member { format!("{new}: !{}", n.text()) } else if *called { return Err(format!("{} passes the function on", here())) } else { format!("{}: !{new}", n.text()) };
            out.names.push(rename(&text));
            return Ok(());
        }
        Kind::BindingElement if *member || p.name() != Some(n) => return Err(format!("{} takes it out of an object", here())),
        Kind::JsxAttribute => {
            let Some(v) = p.initializer() else {
                out.names.push(rename(&format!("{new}={{false}}")));
                return Ok(());
            };
            let value = (v.kind() == Kind::JsxExpression).then(|| v.expression()).flatten().ok_or_else(|| format!("{} sets it to a text", here()))?;
            out.names.push(rename(new));
            out.turn(value);
            return Ok(());
        }
        _ => {}
    }
    if ast::is_declaration(p) && p.name() == Some(n) {
        if p.kind() == Kind::SetAccessor {
            return Err(format!("{} sets it with a function", here()));
        }
        if p.question_token().is_some() {
            return Err(format!("{} lets it be missing, which would then mean the opposite", here()));
        }
        if p.kind() == Kind::VariableDeclaration && p.parent().and_then(|l| l.parent()).is_some_and(|s| matches!(s.kind(), Kind::ForOfStatement | Kind::ForInStatement)) {
            return Err(format!("{} gets it from a loop", here()));
        }
        out.names.push(rename(new));
        // `ok: true` as a type.
        if let Some(t) = p.type_node().filter(|t| t.kind() == Kind::LiteralType) {
            let text = if f.slice(t) == "true" { "false" } else { "true" };
            out.names.push(Edit { at: f.start(t)..f.end(t), text: text.into() });
        }
        let function = function(p);
        if function.is_none() && *called && p.kind() != Kind::MethodSignature {
            return Err(format!("{} declares it in another way", here()));
        }
        return match function {
            Some(function) => results(f, function, out),
            None => {
                p.initializer().into_iter().for_each(|v| out.turn(v));
                Ok(())
            }
        };
    }
    if ast::is_part_of_type_node(n) || ast::is_part_of_type_query(n) {
        out.names.push(rename(new));
        return Ok(());
    }
    if p.kind() == Kind::ExportAssignment {
        return Err(format!("{} exports it for others", here()));
    }
    let mut value = if p.kind() == Kind::PropertyAccessExpression && p.name() == Some(n) { p } else { n };
    let mut up = value.parent();
    if *called {
        let call = up.filter(|c| c.kind() == Kind::CallExpression && c.expression() == Some(value)).ok_or_else(|| format!("{} passes the function on", here()))?;
        value = call;
        up = call.parent();
    }
    while let Some(o) = up.filter(|o| matches!(o.kind(), Kind::ParenthesizedExpression | Kind::NonNullExpression)) {
        value = o;
        up = o.parent();
    }
    // `a?.open` is neither open nor closed without an `a`.
    if ast::is_optional_chain(value) {
        return Err(format!("{} can find nothing to ask, which would then mean the opposite", here()));
    }
    out.names.push(rename(new));
    let Some(up) = up else { return Ok(()) };
    if matches!(up.kind(), Kind::TypeOfExpression | Kind::DeleteExpression) {
        return Err(format!("{} asks about it, and not for its value", here()));
    }
    if up.kind() == Kind::BinaryExpression && up.as_binary_expression().left == value && ast::is_assignment_expression(up, false) {
        let b = up.as_binary_expression();
        if up.parent().is_none_or(|s| s.kind() != Kind::ExpressionStatement) {
            return Err(format!("{} sets it and goes on with the value", here()));
        }
        let operator = match b.operator_token.kind() {
            Kind::EqualsToken => None,
            Kind::BarBarEqualsToken => Some("&&="),
            Kind::AmpersandAmpersandEqualsToken => Some("||="),
            _ => return Err(format!("{} computes with it", here())),
        };
        out.names.extend(operator.map(|o| Edit { at: f.start(b.operator_token)..f.end(b.operator_token), text: o.into() }));
        out.turn(b.right.get());
        return Ok(());
    }
    if ast::is_write_access(n) {
        return Err(format!("{} sets it together with others", here()));
    }
    // Only called for what it does.
    if up.kind() != Kind::ExpressionStatement {
        out.turn(value);
    }
    Ok(())
}

struct Target {
    new: String,
    /// Not a variable or function of its own.
    member: bool,
    called: bool,
}

pub fn invert(e: &Engine, uri: &str, start: &Value, usages: &Usages, new: &str) -> Result<Changed, Value> {
    let gone = || failure("the code has changed since this was offered");
    let target = with_file(e, uri, |f| {
        let at = text::offset(f.text, start);
        let n = name_at(f, &(at..at))?;
        let d = n.parent()?;
        let member = !matches!(d.kind(), Kind::VariableDeclaration | Kind::FunctionDeclaration);
        let new = if n.kind() == Kind::PrivateIdentifier { format!("#{}", new.trim_start_matches('#')) } else { new.to_owned() };
        Some(Target { member, called: function(d).is_some_and(|x| x.kind() != Kind::GetAccessor) || d.kind() == Kind::MethodSignature, new })
    })?
    .ok_or_else(gone)?;
    let mut out = Vec::new();
    for (file, places) in &usages.files {
        if file.contains("/node_modules/") || !file.starts_with("file:") {
            return Err(failure("a package declares it, which can't be changed here"));
        }
        let edits = with_file(e, file, |f| {
            let mut turns = Turns::default();
            let nodes: Vec<P<Node>> = places.iter().filter_map(|p| super::node_at(f, &bytes(f.text, p))).collect();
            if !target.member {
                named(f, &target.new, &nodes)?;
            }
            for n in nodes {
                if !matches!(n.kind(), Kind::Identifier | Kind::PrivateIdentifier | Kind::StringLiteral) {
                    continue;
                }
                mention(e, f, n, &target, usages, &mut turns)?;
            }
            Ok(edited(f, file, turns.edits(f)))
        })?;
        out.push(edits.map_err(|r: Refusal| failure(r))?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_have_opposites() {
        for (a, b) in [("enabled", "disabled"), ("isOpen", "isClosed"), ("isHidden", "isVisible"), ("ready", "notReady"), ("notReady", "ready"), ("isDone", "isNotDone"), ("isNotDone", "isDone"), ("_active", "_inactive"), ("hasItems", "hasNotItems")] {
            assert_eq!(super::opposite(a), b);
        }
    }
}
