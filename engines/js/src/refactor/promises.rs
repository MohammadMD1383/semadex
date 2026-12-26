//! `return a.then(b => ..)` as `const b = await a; ..`. After TypeScript 6
//! (`codefixes/convertToAsyncFunction`), but refused where the order of things would change.

use super::fixes::make_async;
use super::inline_function::{is_member, render_all, renamed};
use super::{Edit, File, Refusal, scope};
use rustc_hash::{FxHashMap, FxHashSet};
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, SymbolFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::P;

/// The `return`s of a function that give a chain of promises.
pub fn chains(function: P<Node>) -> Vec<P<Node>> {
    let is_chain = |e: P<Node>| step(ast::skip_parentheses(e)).is_some();
    let can = matches!(function.kind(), Kind::FunctionDeclaration | Kind::FunctionExpression | Kind::ArrowFunction | Kind::MethodDeclaration);
    let Some(body) = function.body().filter(|_| can && !function.modifier_flags().intersects(ModifierFlags::Async)) else { return Vec::new() };
    if body.kind() != Kind::Block {
        return if is_chain(body) { vec![body] } else { Vec::new() };
    }
    returns(body).into_iter().filter(|r| r.expression().is_some_and(is_chain)).collect()
}

/// The `return`s that belong to the function with this body.
fn returns(body: P<Node>) -> Vec<P<Node>> {
    let mut out = Vec::new();
    scope::walk(body, &mut |n| {
        if n.kind() == Kind::ReturnStatement {
            out.push(n);
        }
        !ast::is_function_like(n) && !ast::is_class_like(n)
    });
    out
}

#[derive(Clone, Copy, PartialEq)]
enum What {
    Then,
    Catch,
    Finally,
}

/// `before.then(callback)`.
#[derive(Clone, Copy)]
struct Step {
    before: P<Node>,
    what: What,
    callback: P<Node>,
    call: P<Node>,
}

fn step(call: P<Node>) -> Option<Step> {
    if call.kind() != Kind::CallExpression || ast::is_optional_chain(call) {
        return None;
    }
    let access = call.expression().filter(|e| e.kind() == Kind::PropertyAccessExpression)?;
    let nothing = |n: P<Node>| n.kind() == Kind::NullKeyword || n.kind() == Kind::Identifier && n.text() == "undefined";
    let (what, callback) = match (access.name()?.text(), call.arguments()) {
        ("then", [a]) => (What::Then, *a),
        ("then", [a, b]) if nothing(*a) => (What::Catch, *b),
        ("catch", [a]) => (What::Catch, *a),
        ("finally", [a]) => (What::Finally, *a),
        _ => return None,
    };
    let before = access.expression()?;
    if callback.kind() == Kind::SpreadElement || before.kind() == Kind::SuperKeyword {
        return None;
    }
    Some(Step { before: ast::skip_parentheses(access.expression()?), what, callback: ast::skip_parentheses(callback), call })
}

fn is_inline(callback: P<Node>) -> bool {
    matches!(callback.kind(), Kind::ArrowFunction | Kind::FunctionExpression)
}

/// Where a value goes.
#[derive(Clone)]
enum To {
    Return,
    /// `const a`, with a pattern or a type. `let` when the code gives it other values.
    New(String, &'static str),
    /// A variable that is there.
    Known(String),
    Nowhere,
}

struct Writer {
    /// New names for what callbacks declare, at each use.
    edits: Vec<Edit>,
    /// All names that the function has.
    names: FxHashSet<&'static str>,
    made: Vec<String>,
}

impl Writer {
    fn fresh(&mut self, base: &str) -> String {
        let name = [base.to_owned()].into_iter().chain((2..).map(|i| format!("{base}{i}"))).find(|n| !self.names.contains(n.as_str()) && !self.made.contains(n)).expect("some number is free");
        self.made.push(name.clone());
        name
    }

    /// Names of callbacks that would meet others once they are in one block.
    fn settle(&mut self, f: &mut File, top: P<Node>, block: P<Node>) {
        let mut callbacks = Vec::new();
        let mut at = top;
        while let Some(s) = step(at) {
            if s.what == What::Then && is_inline(s.callback) {
                callbacks.push(s.callback);
            }
            at = s.before;
        }
        callbacks.reverse();
        let own: Vec<Vec<P<Node>>> = callbacks.iter().map(|c| declared(*c)).collect();
        let used = |n: P<Node>| occurrences(n, &callbacks).into_keys();
        // What an inner block declares does not reach this one.
        let mut outer = FxHashSet::default();
        for (name, places) in occurrences(block, &callbacks) {
            let apart = places.into_iter().all(|n| {
                let symbol = f.checker.get_symbol_at_location_exported(n);
                symbol.is_some_and(|s| {
                    let mut all = scope::declarations(f, s).peekable();
                    all.peek().is_some() && all.all(|d| block.contains(Some(d)) && ast::get_enclosing_block_scope_container(ast::get_root_declaration(d)) != Some(block))
                })
            });
            if !apart {
                outer.insert(name);
            }
        }
        if let Some(function) = block.parent().filter(|p| ast::is_function_like(*p)) {
            function.parameters().iter().for_each(|p| outer.extend(used(*p)));
        }
        let inside: Vec<FxHashSet<&str>> = callbacks.iter().map(|c| c.iter_children().into_iter().flat_map(used).collect()).collect();
        for (i, names) in own.iter().enumerate() {
            for &n in names {
                let name = n.text();
                let elsewhere = (0..own.len()).filter(|j| *j != i).any(|j| {
                    let declares = own[j].iter().any(|o| o.text() == name);
                    if declares { j < i } else { inside[j].contains(name) }
                });
                if !outer.contains(name) && !elsewhere {
                    continue;
                }
                let new = self.fresh(name);
                let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { continue };
                for u in f.checker.get_references_to_symbol_in_file(f.file, symbol) {
                    self.edits.push(renamed(f, u, &new));
                }
            }
        }
    }

    fn text(&self, f: &File, n: P<Node>, indent: &str) -> String {
        render_all(f, &[n], f.start(n)..f.end(n), &self.edits, indent)
    }

    /// A chain as one expression, when no step has code of its own.
    fn value(&self, f: &mut File, e: P<Node>, indent: &str) -> Option<String> {
        let Some(s) = step(e) else {
            let text = self.text(f, e, indent);
            return Some(if tight(e) { format!("await {text}") } else { format!("await ({text})") });
        };
        if s.what != What::Then || is_inline(s.callback) {
            return None;
        }
        let before = self.value(f, s.before, indent)?;
        Some(format!("await {}({before})", self.text(f, s.callback, indent)))
    }

    /// Writes a value where it has to go.
    fn give(&self, f: &File, value: &str, to: &To, indent: &str) -> String {
        let value = value.trim();
        match to {
            To::Return => format!("{indent}return {value}{}\n", f.semi),
            To::New(name, word) => format!("{indent}{word} {name} = {value}{}\n", f.semi),
            To::Known(name) => format!("{indent}{name} = {value}{}\n", f.semi),
            To::Nowhere => format!("{indent}{value}{}\n", f.semi),
        }
    }

    /// The statements for a chain, and whether the code after them can be reached.
    fn chain(&mut self, f: &mut File, e: P<Node>, to: &To, indent: &str, in_try: bool) -> Result<(String, bool), Refusal> {
        let ends = matches!(to, To::Return);
        if let Some(value) = self.value(f, e, indent) {
            // What a function returns is waited for by its caller, except where a `catch` has to see it.
            let value = if ends && !in_try { value.strip_prefix("await ").unwrap_or(&value).to_owned() } else { value };
            return Ok((self.give(f, &value, to, indent), !ends));
        }
        let s = step(e).expect("anything else is a value");
        let line = f.line(f.start(s.callback));
        let access = s.call.expression().expect("a step");
        let between = [f.end(s.before)..f.start(access.name().expect("a step")), f.end(access)..f.start(s.callback), f.end(s.callback)..f.end(s.call)];
        if between.into_iter().any(|r| f.text[r.clone()].contains("//") || f.text[r].contains("/*")) {
            return Err(format!("there is a comment around the callback on line {line}"));
        }
        let inner = format!("{indent}{}", f.unit);
        match s.what {
            What::Then if !is_inline(s.callback) => {
                // `.then(a).then(b)` as `b(await a(result))`.
                let (mut before, mut calls) = (s.before, vec![s.callback]);
                while let Some(s) = step(before).filter(|s| s.what == What::Then && !is_inline(s.callback)) {
                    calls.push(s.callback);
                    before = s.before;
                }
                let name = self.fresh("result");
                let (mut out, _) = self.chain(f, before, &To::New(name.clone(), "const"), indent, in_try)?;
                let called = calls.iter().rev().fold(name, |value, c| {
                    let wait = if value.contains('(') { "await " } else { "" };
                    format!("{}({wait}{value})", self.text(f, *c, indent))
                });
                let wait = if ends && !in_try { "" } else { "await " };
                out += &self.give(f, &format!("{wait}{called}"), to, indent);
                Ok((out, !ends))
            }
            What::Then => {
                let first = match parameter(f, s.callback)? {
                    Some(p) => To::New(self.text(f, p, indent), if is_changed(f, p) { "let" } else { "const" }),
                    None => To::Nowhere,
                };
                let (mut out, _) = self.chain(f, s.before, &first, indent, in_try)?;
                let (rest, open) = self.body(f, s.callback, to, indent, in_try)?;
                out += &rest;
                Ok((out, open))
            }
            What::Catch => {
                let mut out = String::new();
                let to = match to {
                    To::New(name, _) if name.starts_with(['{', '[']) => return Err(format!("line {line} would need a variable for both outcomes, and gets a pattern")),
                    To::New(name, _) => {
                        out += &format!("{indent}let {name}{}\n", f.semi);
                        let end = name.find(|c: char| !crate::text::is_name_char(c)).unwrap_or(name.len());
                        To::Known(name[..end].to_owned())
                    }
                    other => other.clone(),
                };
                let (tried, a) = self.chain(f, s.before, &to, &inner, true)?;
                let (caught, body, b) = if is_inline(s.callback) {
                    let p = parameter(f, s.callback)?.and_then(|p| p.name());
                    let (body, open) = self.body(f, s.callback, &to, &inner, in_try)?;
                    (p.map(|p| self.text(f, p, indent)), body, open)
                } else {
                    let name = self.fresh("error");
                    let wait = if ends && !in_try { "" } else { "await " };
                    let value = format!("{wait}{}({name})", self.text(f, s.callback, indent));
                    (Some(name), self.give(f, &value, &to, &inner), !ends)
                };
                // The callback's parameter is `any`, and that of `catch` may be `unknown`.
                let options = f.program.options();
                let any = if !f.js && options.get_strict_option_value(options.use_unknown_in_catch_variables) { ": any" } else { "" };
                let caught = caught.map_or(String::new(), |c| format!("({c}{any}) "));
                out += &format!("{indent}try {{\n{tried}{indent}}} catch {caught}{{\n{body}{indent}}}\n");
                Ok((out, a || b))
            }
            What::Finally => {
                let mut out = String::new();
                let to = match to {
                    To::New(name, _) => {
                        if name.starts_with(['{', '[']) {
                            return Err(format!("line {line} would need a variable, and gets a pattern"));
                        }
                        out += &format!("{indent}let {name}{}\n", f.semi);
                        let end = name.find(|c: char| !crate::text::is_name_char(c)).unwrap_or(name.len());
                        To::Known(name[..end].to_owned())
                    }
                    other => other.clone(),
                };
                // `.catch(..).finally(..)` is one statement.
                let caught = step(s.before).is_some_and(|s| s.what == What::Catch);
                let (tried, open) = self.chain(f, s.before, &to, if caught { indent } else { &inner }, true)?;
                let last = if is_inline(s.callback) {
                    if parameter(f, s.callback)?.is_some() {
                        return Err(format!("the callback on line {line} has a parameter, which `finally` never gives"));
                    }
                    self.body(f, s.callback, &To::Nowhere, &inner, in_try)?.0
                } else {
                    let call = format!("await {}()", self.text(f, s.callback, indent));
                    self.give(f, &call, &To::Nowhere, &inner)
                };
                out += &if caught { tried.trim_end().to_owned() } else { format!("{indent}try {{\n{tried}{indent}}}") };
                out += &format!(" finally {{\n{last}{indent}}}\n");
                Ok((out, open))
            }
        }
    }

    /// The code of a callback, with what it returns put where it has to go.
    fn body(&mut self, f: &mut File, callback: P<Node>, to: &To, indent: &str, in_try: bool) -> Result<(String, bool), Refusal> {
        let line = f.line(f.start(callback));
        let ends = matches!(to, To::Return);
        let generator = callback.kind() == Kind::FunctionExpression && callback.as_function_expression().asterisk_token().is_some();
        if generator || callback.kind() == Kind::FunctionExpression && super::rewrite::own_context(callback).is_some() {
            return Err(format!("the callback on line {line} has its own `this` or `arguments`"));
        }
        let body = callback.body().ok_or("a callback has no body")?;
        // `.then(a => b(a).then(..))`: the inner chain comes apart too.
        let nested = |e: P<Node>| step(ast::skip_parentheses(e)).is_some();
        if body.kind() != Kind::Block {
            let e = ast::skip_parentheses(body);
            if nested(e) && !ends {
                return self.chain(f, e, to, indent, in_try);
            }
            let text = self.text(f, e, indent);
            let t = f.checker.get_type_at_location(e);
            let nothing = t.flags().intersects(TypeFlags::Void | TypeFlags::Undefined);
            let wait = (in_try || !ends) && may_be_promise(f, e);
            let text = match wait {
                true if tight(e) => format!("await {text}"),
                true => format!("await ({text})"),
                false => text,
            };
            if nothing && ends {
                return Ok((self.give(f, &text, &To::Nowhere, indent), true));
            }
            let text = if matches!(to, To::Nowhere) && text.starts_with('{') { format!("({text})") } else { text };
            return Ok((self.give(f, &text, to, indent), !ends));
        }
        let statements = body.statements();
        let (Some(&first), Some(&last)) = (statements.first(), statements.last()) else {
            return match to {
                To::New(..) | To::Known(_) => Err(format!("the callback on line {line} returns nothing, and the next one takes a value")),
                _ => Ok((String::new(), true)),
            };
        };
        let mut edits = Vec::new();
        for r in returns(body) {
            let value = r.expression();
            let wait = (in_try || !ends) && value.is_some_and(|v| may_be_promise(f, v));
            let mark = value.map(|v| (f.start(v), f.end(v), tight(ast::skip_parentheses(v))));
            if !ends {
                if r != last {
                    return Err(format!("line {} returns before the end of its callback", f.line(f.start(r))));
                }
                let word = match to {
                    To::New(name, word) => format!("{word} {name} = "),
                    To::Known(name) => format!("{name} = "),
                    _ => String::new(),
                };
                let Some((start, ..)) = mark else { return Err(format!("line {} returns nothing", f.line(f.start(r)))) };
                edits.push(Edit { at: f.start(r)..start, text: word });
            }
            if let Some((start, end, tight)) = mark.filter(|_| wait) {
                edits.push(Edit { at: start..start, text: if tight { "await ".into() } else { "await (".into() } });
                if !tight {
                    edits.push(Edit { at: end..end, text: ")".into() });
                }
            }
        }
        if matches!(to, To::New(..) | To::Known(_)) && last.kind() != Kind::ReturnStatement {
            return Err(format!("the callback on line {line} returns nothing at its end, and the next one takes a value"));
        }
        let open = f.text[..f.start(first)].rfind('{').filter(|o| *o >= f.start(body)).unwrap_or(f.start(body)) + 1;
        // Comments in front of the first statement and behind the last one stay.
        let from = open + f.text[open..].len() - f.text[open..].trim_start().len();
        let end = f.text[..f.end(body) - 1].trim_end().len();
        let kept = self.edits.len();
        self.edits.append(&mut edits);
        let code = render_all(f, &[body], from..end, &self.edits, indent);
        self.edits.truncate(kept);
        let semi = if last.kind() == Kind::ReturnStatement && !ends && !code.ends_with(';') && end == f.end(last) { f.semi } else { "" };
        Ok((format!("{indent}{code}{semi}\n"), !scope::exits(last)))
    }
}

/// The variables in some code by name, without what is in the callbacks of the chain itself.
fn occurrences(block: P<Node>, callbacks: &[P<Node>]) -> FxHashMap<&'static str, Vec<P<Node>>> {
    let mut out: FxHashMap<&str, Vec<P<Node>>> = FxHashMap::default();
    scope::walk(block, &mut |n| {
        if n.kind() == Kind::Identifier && !is_member(n) {
            out.entry(n.text()).or_default().push(n);
        }
        !callbacks.contains(&n)
    });
    out
}

/// The names that a callback brings into the block it goes to.
fn declared(callback: P<Node>) -> Vec<P<Node>> {
    let mut out = Vec::new();
    let mut names = |n: P<Node>| {
        scope::walk(n, &mut |n| {
            if n.kind() == Kind::Identifier && n.parent().is_some_and(|p| p.name() == Some(n) && matches!(p.kind(), Kind::Parameter | Kind::VariableDeclaration | Kind::BindingElement)) {
                out.push(n);
            }
            !ast::is_function_like(n) && !ast::is_class_like(n)
        });
    };
    callback.parameters().iter().for_each(|p| names(*p));
    let Some(body) = callback.body().filter(|b| b.kind() == Kind::Block) else { return out };
    for s in body.statements() {
        if s.kind() == Kind::VariableStatement {
            names(*s);
        }
    }
    for s in body.statements() {
        if matches!(s.kind(), Kind::FunctionDeclaration | Kind::ClassDeclaration | Kind::InterfaceDeclaration | Kind::TypeAliasDeclaration | Kind::EnumDeclaration) {
            out.extend(s.name());
        }
    }
    out
}

fn is_changed(f: &mut File, p: P<Node>) -> bool {
    let mut names = Vec::new();
    scope::walk(p, &mut |n| {
        names.extend(Some(n).filter(|n| n.kind() == Kind::Identifier));
        true
    });
    names.into_iter().filter_map(|n| f.checker.get_symbol_at_location_exported(n)).collect::<Vec<_>>().into_iter().any(|s| {
        f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().any(|u| !scope::names(u, s) && ast::is_write_access(u))
    })
}

fn parameter(f: &File, callback: P<Node>) -> Result<Option<P<Node>>, Refusal> {
    let line = f.line(f.start(callback));
    match callback.parameters() {
        [] => Ok(None),
        [p] if p.initializer().is_none() && !f.slice(*p).starts_with("...") && !f.slice(*p).contains('?') => Ok(Some(*p)),
        [_] => Err(format!("the parameter on line {line} is optional, has a default or takes the rest")),
        _ => Err(format!("the callback on line {line} has more than one parameter")),
    }
}

/// Whether `await` can stand before an expression without parentheses.
fn tight(e: P<Node>) -> bool {
    ast::get_expression_precedence(e) >= ast::OperatorPrecedence::Unary
}

fn may_be_promise(f: &mut File, e: P<Node>) -> bool {
    let t = f.checker.get_type_at_location(e);
    t.flags().intersects(TypeFlags::AnyOrUnknown | TypeFlags::Instantiable) || f.checker.get_awaited_type_exported(t).is_none_or(|a| a != t)
}

pub fn convert(f: &mut File, function: P<Node>) -> Result<Vec<Edit>, Refusal> {
    let signature = f.checker.get_signature_from_declaration_exported(function);
    let t = f.checker.get_return_type_of_signature_exported(signature);
    let promise = t.symbol().is_some_and(|s| s.name() == "Promise" && s.flags().intersects(SymbolFlags::Interface));
    if !promise && !(f.js && t.flags().intersects(TypeFlags::Any)) {
        return Err(format!("it returns `{}`, and an async function always returns a `Promise`", f.checker.type_to_string_exported(t)));
    }
    let body = function.body().ok_or("it has no body here")?;
    let star = match function.kind() {
        Kind::FunctionDeclaration => function.as_function_declaration().asterisk_token(),
        Kind::FunctionExpression => function.as_function_expression().asterisk_token(),
        Kind::MethodDeclaration => function.as_method_declaration().asterisk_token(),
        _ => None,
    };
    if star.is_some() {
        return Err("it is a generator".into());
    }
    let mut names = FxHashSet::default();
    scope::walk(function, &mut |n| {
        if n.kind() == Kind::Identifier {
            names.insert(n.text());
        }
        true
    });
    let mut writer = Writer { edits: Vec::new(), names, made: Vec::new() };
    let mut edits = make_async(f, body).ok_or("it can't be async")?;
    for r in chains(function) {
        if r == body {
            let outer = f.indent(f.start(function));
            let indent = format!("{outer}{}", f.unit);
            let e = ast::skip_parentheses(body);
            writer.settle(f, e, body);
            let (code, _) = writer.chain(f, e, &To::Return, &indent, false)?;
            // `(` around the value goes too.
            let arrow = function.as_arrow_function().equals_greater_than_token.ok_or("it has no `=>`")?;
            edits.push(Edit { at: f.end(arrow)..f.end(body), text: format!(" {{\n{code}{outer}}}") });
            continue;
        }
        let line = f.line(f.start(r));
        if ast::find_ancestor(r, |n| n == function || n.kind() == Kind::TryStatement).is_some_and(|n| n != function) {
            return Err(format!("line {line} is in a `try`, which would then see errors of the promise too"));
        }
        let block = r.parent().ok_or("a return stands nowhere")?;
        let alone = block.kind() != Kind::Block;
        // `if (a)`, and the `return` on a line of its own.
        let head = f.text[..f.start(r)].trim_end();
        let below = head.len() < f.line_start(f.start(r)) && !f.text[f.line_start(head.len())..head.len()].contains("//");
        let below = alone && below;
        let outer = f.indent(if below { head.len() } else { f.start(r) });
        let indent = if alone { format!("{outer}{}", f.unit) } else { outer.to_owned() };
        let e = ast::skip_parentheses(r.expression().expect("a chain"));
        writer.settle(f, e, if alone { r } else { block });
        let (mut code, open) = writer.chain(f, e, &To::Return, &indent, false)?;
        if open && !scope::is_last_in_function(r) {
            code += &format!("{indent}return{}\n", f.semi);
        }
        if !alone {
            edits.push(Edit { at: f.start(r)..f.end(r), text: code.trim().to_owned() });
            continue;
        }
        let (from, space) = if below { (head.len(), " ") } else { (f.start(r), "") };
        edits.push(Edit { at: from..f.end(r), text: format!("{space}{{\n{code}{outer}}}") });
    }
    Ok(edits)
}
