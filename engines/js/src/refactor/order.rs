//! Whether an expression can be evaluated later than where it stands: what it does must not come
//! after something that it had come before, and what it looks at must not have changed by then.

use super::scope::{self, walk};
use super::{File, Refusal};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, Symbol, SymbolFlags};
use tsrs_checker::{SignatureKind, TypeFlags};
use tsrs_core::P;

/// What evaluating something has to do with everything else.
#[derive(Default, Clone, Copy)]
pub struct Doing {
    /// It calls, waits or assigns, so its place among others like it matters.
    pub acts: bool,
    /// It looks at what others may change.
    pub looks: bool,
}

/// Methods and functions of the language that only give an answer.
const ANSWERS: &[&str] = &[
    "Array.at Array.concat Array.entries Array.every Array.filter Array.find Array.findIndex Array.findLast Array.flat Array.flatMap Array.includes \
     Array.indexOf Array.join Array.keys Array.lastIndexOf Array.map Array.reduce Array.slice Array.some Array.toReversed Array.toSorted Array.values Array.with",
    "Map.get Map.has Map.keys Map.values Map.entries Set.has Set.keys Set.values Set.entries WeakMap.get WeakMap.has WeakSet.has Object.hasOwnProperty",
    "ObjectConstructor.keys ObjectConstructor.values ObjectConstructor.entries ObjectConstructor.fromEntries ObjectConstructor.hasOwn \
     ObjectConstructor.getPrototypeOf ArrayConstructor.from ArrayConstructor.isArray ArrayConstructor.of JSON.stringify JSON.parse",
];

/// Whether a member of an interface of the language, such as `Array.map`, only gives an answer.
fn only_answers(owner: &str, name: &str) -> bool {
    let owner = owner.strip_prefix("Readonly").filter(|o| !o.is_empty()).unwrap_or(owner);
    match owner {
        "String" | "Number" | "BigInt" | "Boolean" | "StringConstructor" | "NumberConstructor" => true,
        "Math" => name != "random",
        _ => ANSWERS.iter().flat_map(|a| a.split_whitespace()).any(|a| a.split_once('.') == Some((owner, name))),
    }
}

/// Whether the language itself, or the platform, declares this.
pub fn is_of_library(f: &File, s: P<Symbol>) -> bool {
    s.declarations().first().and_then(|&d| ast::get_source_file_of_node(d)).is_some_and(|d| f.program.is_source_file_default_library(d.path()))
}

/// Whether something changes this property, as far as can be told without going through the project:
/// here, or in the file that declares it.
fn changes(f: &mut File, s: P<Symbol>) -> bool {
    if is_of_library(f, s) {
        return matches!(s.name(), "length" | "size" | "value" | "current" | "lastIndex");
    }
    let mut files = vec![f.file];
    files.extend(s.declarations().iter().filter_map(|d| ast::get_source_file_of_node(*d)).filter(|o| *o != f.file));
    files.dedup();
    files.into_iter().any(|file| f.checker.get_references_to_symbol_in_file(file, s).into_iter().any(|r| ast::is_write_access(r) && !s.declarations().iter().any(|d| d.name() == Some(r))))
}

/// Whether `a.b` is a property that nothing seems to change.
fn stays(f: &mut File, n: P<Node>) -> bool {
    n.kind() == Kind::PropertyAccessExpression && n.name().and_then(|m| f.checker.get_symbol_at_location_exported(m)).is_some_and(|s| !changes(f, s))
}

/// Whether an expression can go when nothing asks for its value.
pub fn can_go(f: &mut File, n: P<Node>) -> bool {
    (scope::is_pure(n) || super::inline::reads(n)) && !has_getter(f, n)
}

/// Whether reading this property runs code of its own.
pub fn is_getter(s: P<Symbol>) -> bool {
    s.flags().intersects(SymbolFlags::GetAccessor) && s.declarations().iter().any(|d| ast::get_source_file_of_node(*d).is_some_and(|f| !f.is_declaration_file()))
}

/// Whether the property that `name` names, as in `a.name`, runs code of its own.
pub fn gets(f: &mut File, name: P<Node>) -> bool {
    f.checker.get_symbol_at_location_exported(name).is_some_and(is_getter) || f.js && defined_getter(f.text, name.text())
}

/// Older code defines a getter with a call: `Object.defineProperty(A.prototype, "b", { get: ..`.
fn defined_getter(text: &str, name: &str) -> bool {
    let quoted = |rest: &str| rest.split_once(['"', '\'']).and_then(|(before, r)| r.strip_prefix(name).filter(|r| !before.contains(['(', ';']) && r.starts_with(['"', '\''])).map(|r| r[1..].trim_start().trim_start_matches([',', ' ', '\n', '\r', '\t', '{', '(']).to_owned()));
    let called = text.match_indices("__defineGetter__(").any(|(i, m)| quoted(&text[i + m.len()..]).is_some());
    called || text.match_indices("defineProperty(").any(|(i, m)| quoted(&text[i + m.len()..]).is_some_and(|r| {
        let until = r.find("defineProperty(").unwrap_or(r.len());
        crate::text::mentions(&r[..until], "get").next().is_some()
    }))
}

/// Whether an expression reads a property that runs code of its own.
pub fn has_getter(f: &mut File, n: P<Node>) -> bool {
    let mut found = false;
    walk(n, &mut |n| {
        if n.kind() == Kind::PropertyAccessExpression {
            found |= n.name().is_some_and(|m| gets(f, m));
        }
        !found && !ast::is_function_like(n)
    });
    found
}

/// Whether a call only gives an answer. Its arguments are looked at elsewhere.
fn answers(f: &mut File, call: P<Node>) -> bool {
    let Some(callee) = call.expression() else { return false };
    let name = match callee.kind() {
        Kind::PropertyAccessExpression => callee.name(),
        Kind::Identifier => Some(callee),
        _ => None,
    };
    let Some(symbol) = name.and_then(|n| f.checker.get_symbol_at_location_exported(n)) else { return false };
    if !is_of_library(f, symbol) {
        return false;
    }
    let name = symbol.name();
    if callee.kind() == Kind::Identifier {
        return matches!(name, "String" | "Number" | "Boolean" | "BigInt" | "Symbol" | "parseInt" | "parseFloat" | "isNaN" | "isFinite" | "encodeURIComponent" | "decodeURIComponent" | "encodeURI" | "decodeURI" | "structuredClone")
            || call.kind() == Kind::NewExpression && matches!(name, "Map" | "Set" | "WeakMap" | "WeakSet" | "Array" | "Error" | "TypeError" | "RangeError" | "URL" | "RegExp" | "Uint8Array");
    }
    let owner = symbol.declarations().first().and_then(|d| d.parent()).and_then(|p| p.name()).map_or("", |n| n.text());
    only_answers(owner, name)
}

/// What one node does by itself, without what is in it.
fn alone(f: &mut File, n: P<Node>) -> Doing {
    let (acts, looks) = (Doing { acts: true, looks: true }, Doing { acts: false, looks: true });
    let p = n.parent();
    match n.kind() {
        Kind::CallExpression | Kind::NewExpression => {
            if answers(f, n) { looks } else { acts }
        }
        Kind::AwaitExpression | Kind::YieldExpression | Kind::DeleteExpression | Kind::TaggedTemplateExpression => acts,
        Kind::PropertyAccessExpression | Kind::ElementAccessExpression => {
            let callee = p.is_some_and(|p| matches!(p.kind(), Kind::CallExpression | Kind::NewExpression) && p.expression() == Some(n));
            if ast::is_write_access(n) {
                return acts;
            }
            if callee {
                return Doing::default();
            }
            let name = n.name().filter(|_| n.kind() == Kind::PropertyAccessExpression);
            if name.is_some_and(|m| gets(f, m)) {
                return acts;
            }
            let Some(symbol) = name.and_then(|m| f.checker.get_symbol_at_location_exported(m)) else { return looks };
            let fixed = SymbolFlags::Method | SymbolFlags::EnumMember | SymbolFlags::Function | SymbolFlags::Class | SymbolFlags::Enum | SymbolFlags::BlockScopedVariable;
            let is_text = n.expression().map(|e| f.checker.get_type_at_location(e)).is_some_and(|t| t.flags().intersects(TypeFlags::StringLike));
            let readonly = tsrs_checker::get_declaration_modifier_flags_from_symbol_exported(symbol).intersects(ModifierFlags::Readonly);
            if symbol.flags().intersects(fixed) || is_text || readonly && !is_of_library(f, symbol) { Doing::default() } else { looks }
        }
        Kind::ObjectBindingPattern | Kind::ArrayBindingPattern | Kind::SpreadElement | Kind::SpreadAssignment | Kind::ForOfStatement | Kind::ForInStatement => looks,
        // What only this function has, others neither see nor change.
        Kind::Identifier if p.is_some_and(|p| p.name() != Some(n) || p.kind() == Kind::ShorthandPropertyAssignment) => {
            let Some(s) = f.checker.get_symbol_at_location_exported(n).filter(|s| s.flags().intersects(SymbolFlags::Variable)) else { return Doing::default() };
            let home = s.value_declaration().and_then(ast::get_containing_function);
            let all = f.checker.get_references_to_symbol_in_file(f.file, s);
            let shared = all.iter().any(|r| ast::get_containing_function(*r) != home);
            let changes = all.iter().any(|r| ast::is_write_access(*r) && !scope::names(*r, s));
            match shared && changes {
                true if ast::is_write_access(n) => acts,
                true => looks,
                false => Doing::default(),
            }
        }
        _ => Doing::default(),
    }
}

/// What evaluating an expression does. A function in it runs only when it is handed to a call.
pub fn of(f: &mut File, n: P<Node>) -> Doing {
    let mut all = Doing::default();
    walk(n, &mut |n| {
        if ast::is_part_of_type_node(n) || ast::is_function_like(n) && !n.parent().is_some_and(|p| p.kind() == Kind::CallExpression) {
            return false;
        }
        let one = alone(f, n);
        (all.acts, all.looks) = (all.acts || one.acts, all.looks || one.looks);
        !all.acts
    });
    all
}

/// Whether code runs other functions, or lets others run.
pub fn calls(f: &mut File, n: P<Node>) -> bool {
    let mut found = false;
    walk(n, &mut |n| {
        let one = match n.kind() {
            // Those of packages only run what they are given.
            Kind::CallExpression | Kind::NewExpression => {
                let symbol = n.expression().and_then(|c| f.checker.get_symbol_at_location_exported(c.name().filter(|_| c.kind() == Kind::PropertyAccessExpression).unwrap_or(c)));
                let from_outside = symbol.is_some_and(|s| s.declarations().first().and_then(|d| ast::get_source_file_of_node(*d)).is_some_and(|s| s.is_declaration_file()));
                let given = |f: &mut File, a: P<Node>| {
                    let t = f.checker.get_type_at_location(a);
                    !f.checker.get_signatures_of_type_exported(t, SignatureKind::Call).is_empty()
                };
                !from_outside || n.arguments().iter().any(|a| given(f, *a))
            }
            Kind::AwaitExpression | Kind::YieldExpression | Kind::TaggedTemplateExpression => true,
            Kind::ForOfStatement => n.expression().is_some_and(|e| !scope::is_plain(e)),
            Kind::PropertyAccessExpression => n.name().is_some_and(|m| gets(f, m)),
            _ => false,
        };
        found |= one;
        !found
    });
    found
}

/// `a.b` in `a.b = value`, which nothing reads, or in `a.b += value`, which is read first and changed last.
fn target_of(n: P<Node>, value: P<Node>) -> Option<bool> {
    let p = n.parent().filter(|p| p.kind() == Kind::BinaryExpression && p.end() >= value.end())?;
    let b = p.as_binary_expression();
    (b.left == n && ast::is_assignment_expression(p, false)).then(|| b.operator_token.kind() != Kind::EqualsToken)
}

/// Refuses when an expression can't be evaluated before the statement, or the expression, it is in.
pub fn earlier(f: &mut File, around: P<Node>, e: P<Node>) -> Result<(), Refusal> {
    let does = of(f, e);
    if !does.acts && !does.looks {
        return Ok(());
    }
    let to = f.start(e);
    let mut found = None;
    walk(around, &mut |n| {
        if found.is_some() || f.start(n) >= to || ast::is_part_of_type_node(n) || ast::is_function_like(n) {
            return false;
        }
        if n.end() > e.pos() && f.end(n) > to {
            return true;
        }
        let one = match target_of(n, e) {
            Some(read) => Doing { acts: false, looks: read },
            None => alone(f, n),
        };
        if one.acts || does.acts && one.looks && !stays(f, n) {
            found = Some(tidy(f.slice(n)));
        }
        found.is_none()
    });
    match found {
        Some(n) => Err(format!("`{n}` comes before it, and would come after the constant")),
        None => Ok(()),
    }
}

fn tidy(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > 40 { format!("{}..", s.chars().take(38).collect::<String>()) } else { s }
}

/// Refuses when the value of the variable `d` can't be evaluated where `at` is, in the same function.
pub fn later(f: &mut File, d: P<Node>, value: P<Node>, at: P<Node>) -> Result<(), Refusal> {
    let does = of(f, value);
    if !does.acts && !does.looks {
        return Ok(());
    }
    let line = f.line(f.start(at));
    let list = d.parent().unwrap_or(d);
    let block = list.parent().and_then(|s| s.parent()).unwrap_or(list);
    if does.acts {
        let mut n = at;
        while let Some(p) = n.parent().filter(|_| n != block) {
            let maybe = match p.kind() {
                Kind::IfStatement | Kind::SwitchStatement | Kind::WhileStatement => p.expression() != Some(n),
                Kind::ConditionalExpression => p.as_conditional_expression().condition != n,
                Kind::BinaryExpression => {
                    let b = p.as_binary_expression();
                    b.right.get() == n && matches!(b.operator_token.kind(), Kind::AmpersandAmpersandToken | Kind::BarBarToken | Kind::QuestionQuestionToken | Kind::AmpersandAmpersandEqualsToken | Kind::BarBarEqualsToken | Kind::QuestionQuestionEqualsToken)
                }
                Kind::CallExpression | Kind::ElementAccessExpression => p.expression() != Some(n) && ast::is_optional_chain(p),
                Kind::CatchClause | Kind::CaseClause | Kind::DefaultClause | Kind::TryStatement => true,
                _ => false,
            };
            if maybe {
                return Err(format!("its value does something, and line {line} may not run, or inside a `try`"));
            }
            n = p;
        }
    }
    let (from, to) = (d.end(), f.start(at) as u32);
    let mut found = None;
    walk(block, &mut |n| {
        if found.is_some() || n.end() <= from || f.start(n) as u32 >= to || ast::is_part_of_type_node(n) || ast::is_function_like(n) {
            return false;
        }
        let target = target_of(n, at);
        let over = n.pos() < from || n.end() > at.end() || f.end(n) as u32 > to;
        if over || target == Some(false) {
            return true;
        }
        let leaves = matches!(n.kind(), Kind::ReturnStatement | Kind::ThrowStatement | Kind::BreakStatement | Kind::ContinueStatement);
        let one = if target.is_some() { Doing { acts: false, looks: true } } else { alone(f, n) };
        if one.acts || does.acts && (one.looks || leaves) {
            found = Some((f.line(f.start(n)), one.acts, leaves));
        }
        found.is_none()
    });
    match found {
        Some((l, _, true)) => Err(format!("its value does something, and line {l} may leave before line {line}")),
        Some((l, true, _)) if does.acts => Err(format!("its value would be made after what line {l} does, and now is before it")),
        Some((l, true, _)) => Err(format!("line {l} may change what its value looks at")),
        Some((l, ..)) => Err(format!("its value may change what line {l} looks at")),
        None => Ok(()),
    }
}
