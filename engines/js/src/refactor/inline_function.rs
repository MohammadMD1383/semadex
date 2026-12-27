//! Inline a function or a method: put its code where it is called, and take the declaration away.
//! A function that is one expression goes into the place of the call. Anything longer goes before
//! the statement with the call, as long as nothing in that statement happens earlier than the call.

use super::fixes::at;
use super::inline::{parentheses, reads};
use super::order;
use super::project::{Changed, Usages, call_of, deletion, edited, function_of, name_at, own_parameters, removal};
use super::scope::{self, Facts, visible};
use super::{Edit, File, Refusal, bytes, with_file};
use crate::{Engine, failure, text};
use serde_json::Value;
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags, Symbol, SymbolFlags};
use tsrs_checker::TypeFlags;
use tsrs_core::P;

/// What there is to know about the function before looking at a call.
struct Inlined {
    name: P<Node>,
    declaration: P<Node>,
    function: P<Node>,
    /// The only expression it consists of.
    value: Option<P<Node>>,
    /// Whether that expression is what it returns.
    returns: bool,
    /// All its statements, and those before the `return` at the end.
    all: &'static [P<Node>],
    before: &'static [P<Node>],
    result: Option<P<Node>>,
    /// It returns at other places than at its end.
    early: bool,
    /// Every `return` is without a value.
    bare: bool,
    is_async: bool,
    class: Option<P<Node>>,
    facts: Facts,
    this: Vec<P<Node>>,
    parameters: Vec<P<Node>>,
    /// What its own names stand for, as far as they would stand next to the caller's.
    locals: Vec<P<Symbol>>,
    /// All names it declares, also further inside.
    declared: Vec<String>,
}

pub fn offer(f: &mut File, n: P<Node>, function: P<Node>) -> Result<(), Refusal> {
    Inlined::of(f, n, function).map(|_| ())
}

pub fn inline(e: &Engine, uri: &str, start: &Value, usages: &Usages) -> Result<Changed, Value> {
    if let Some((other, _)) = usages.files.iter().find(|(f, _)| f != uri) {
        return Err(failure(format!("it is also used in {other}")));
    }
    let gone = || failure("the code has changed since this was offered");
    let edits = with_file(e, uri, |f| {
        let start = text::offset(f.text, start);
        let n = name_at(f, &(start..start)).ok_or_else(gone)?;
        let function = function_of(n).ok_or_else(gone)?;
        let i = Inlined::of(f, n, function).map_err(failure)?;
        i.everywhere(f, usages).map(|edits| edited(f, uri, edits)).map_err(failure)
    })??;
    Ok(vec![edits])
}

/// Where the code of a function goes.
enum Place {
    /// The call is a statement of its own.
    Statement(P<Node>),
    /// `return f()`
    Return(P<Node>),
    /// `() => f()`
    Arrow(P<Node>),
    /// The call is evaluated before anything else in the statement.
    Within(P<Node>),
}

/// What becomes of the variables that take the result.
enum Part {
    /// A local of the function gets the name.
    Renamed(P<Symbol>, String),
    Declared(String, P<Node>),
}

/// The code of a call so far.
struct Call {
    /// What is replaced: the call, or `await` with it.
    target: P<Node>,
    line: usize,
    /// Replacements inside the function's code.
    edits: Vec<Edit>,
    /// Statements that come first.
    lines: Vec<String>,
}

impl Inlined {
    fn of(f: &mut File, n: P<Node>, function: P<Node>) -> Result<Inlined, Refusal> {
        let body = function.body().ok_or("it has no body here")?;
        let d = n.parent().ok_or("it is not declared here")?;
        if ast::get_function_flags(Some(function)).intersects(ast::FunctionFlags::Generator) {
            return Err("it is a generator".into());
        }
        let class = d.parent().filter(|_| matches!(d.kind(), Kind::MethodDeclaration | Kind::PropertyDeclaration)).filter(|c| ast::is_class_like(*c));
        if class.is_none() && !matches!(d.kind(), Kind::FunctionDeclaration | Kind::VariableDeclaration) {
            return Err("only functions and methods of classes can be inlined".into());
        }
        if ast::get_combined_modifier_flags(d).intersects(ModifierFlags::Export) {
            return Err("it is exported".into());
        }
        if d.kind() == Kind::VariableDeclaration && !ast::is_var_const(d) {
            return Err("another function can be assigned to it".into());
        }
        if let Some(c) = class {
            method_is_known(f, c, d, n)?;
        }
        if function.type_node().is_some_and(|t| t.kind() == Kind::TypePredicate) {
            return Err("TypeScript relies on what it says about the type".into());
        }
        if d.symbol().is_some_and(|s| scope::declarations(f, s).count() > 1) {
            return Err("it has overloads".into());
        }
        let block = body.kind() == Kind::Block;
        let all = if block { body.statements() } else { &[] };
        if all.first().is_some_and(|s| ast::is_prologue_directive(*s)) {
            return Err("it begins with a directive".into());
        }
        let last = all.last().filter(|s| s.kind() == Kind::ReturnStatement);
        let before = &all[..all.len() - usize::from(last.is_some())];
        let result = if block { last.and_then(|r| r.expression()) } else { Some(body) };
        let value = match all {
            [] if !block => Some(body),
            [s] if matches!(s.kind(), Kind::ReturnStatement | Kind::ExpressionStatement) => s.expression(),
            _ => None,
        };
        let facts = Facts::of(f, if block { all } else { std::slice::from_ref(&body) });
        let mut this = Vec::new();
        for s in if block { all } else { std::slice::from_ref(&body) } {
            own_this(*s, &mut this);
        }
        let mut i = Inlined {
            name: n,
            declaration: d,
            function,
            value,
            returns: result.is_some(),
            all,
            before,
            result,
            early: facts.returns.iter().any(|r| Some(r) != last),
            bare: facts.returns.iter().all(|r| r.expression().is_none()),
            is_async: ast::is_async_function(function),
            class,
            facts,
            this,
            parameters: function.parameters().to_vec(),
            locals: Vec::new(),
            declared: Vec::new(),
        };
        if i.parameters.len() != own_parameters(function).len() {
            return Err("only plain parameters can be replaced".into());
        }
        let lexical = function.kind() == Kind::ArrowFunction;
        if i.facts.new_target || !lexical && (i.facts.arguments || class.is_none() && (i.facts.this.is_some() || i.facts.super_)) {
            return Err("it uses `this` or `arguments`".into());
        }
        let whole = Facts::of(f, function.parameters());
        for u in i.facts.uses.iter().chain(&whole.uses).filter(|u| scope::names(u.node, u.symbol)) {
            i.declared.push(u.node.text().to_owned());
            let outermost = |d: P<Node>| {
                let v = ast::get_root_declaration(d);
                v.kind() == Kind::VariableDeclaration && !v.parent().is_some_and(|l| l.flags().intersects(NodeFlags::BlockScoped)) && ast::get_containing_function(v) == Some(function)
                    || ast::get_enclosing_block_scope_container(v) == Some(function)
            };
            if scope::declarations(f, u.symbol).any(outermost) && !i.locals.iter().any(|l| scope::same(*l, u.symbol)) {
                if u.symbol.declarations().iter().filter(|d| ast::get_root_declaration(**d).kind() == Kind::Parameter).count() == 1 && u.symbol.declarations().len() > 1 {
                    return Err(format!("it declares its parameter `{}` again", u.symbol.name()));
                }
                i.locals.push(u.symbol);
            }
        }
        Ok(i)
    }

    fn everywhere(&self, f: &mut File, usages: &Usages) -> Result<Vec<Edit>, Refusal> {
        let mut edits: Vec<Edit> = Vec::new();
        let mut taken = Vec::new();
        let mut calls = 0;
        for r in usages.files.iter().flat_map(|(_, r)| r) {
            let range = bytes(f.text, r);
            let Some(u) = at(f, &range).filter(|u| *u != self.name) else { continue };
            let line = f.line(f.start(u));
            if u.parent().is_some_and(|p| self.class.is_some() && ast::is_class_element(p) && p.name() == Some(u)) {
                return Err(format!("line {line} declares it again"));
            }
            let call = call_of(u).filter(|c| c.kind() == Kind::CallExpression && !ast::is_optional_chain(*c)).ok_or_else(|| format!("line {line} uses it without calling it"))?;
            let d = self.declaration;
            if d.pos() <= u.pos() && u.end() <= d.end() {
                return Err("it calls itself".into());
            }
            let mut target = call;
            if self.is_async {
                target = call.parent().filter(|p| p.kind() == Kind::AwaitExpression).ok_or_else(|| format!("line {line} doesn't wait for it, and it is async"))?;
            }
            let edit = self.at(f, call, target, line, &mut taken)?;
            if edits.iter().any(|e| e.at.start < edit.at.end && edit.at.start < e.at.end) {
                return Err(format!("line {line} calls it inside its own arguments; inline the variable or call first"));
            }
            edits.push(edit);
            calls += 1;
        }
        if calls == 0 {
            return Err("it is never called; delete it instead".into());
        }
        edits.extend(deletion(f, self.name).and_then(Result::ok).ok_or("its declaration can't be removed")?);
        Ok(edits)
    }

    fn at(&self, f: &mut File, call: P<Node>, target: P<Node>, line: usize, taken: &mut Vec<(P<Node>, String)>) -> Result<Edit, Refusal> {
        let edits = self.this_at(f, call, line)?;
        self.names_at(f, &self.facts, call, line)?;
        if call.arguments().iter().any(|a| a.kind() == Kind::SpreadElement) {
            return Err(format!("the arguments on line {line} don't match the parameters"));
        }
        let one = match self.value {
            Some(v) => match self.as_expression(f, v, call, target, line, &edits) {
                Ok(edit) => return Ok(edit),
                Err(e) => Some(e),
            },
            None => None,
        };
        let c = Call { target, line, edits, lines: Vec::new() };
        self.as_statements(f, c, call, taken).map_err(|e| one.unwrap_or(e))
    }

    /// Checks what `this` and private names mean at a call, and says what `this` becomes.
    fn this_at(&self, f: &mut File, call: P<Node>, line: usize) -> Result<Vec<Edit>, Refusal> {
        let container = |n| ast::get_this_container(n, false, false);
        let lexical = self.function.kind() == Kind::ArrowFunction;
        let uses = self.facts.this.is_some() || self.facts.super_;
        let Some(class) = self.class else {
            if lexical && (uses || self.facts.arguments) && container(call) != container(self.declaration) {
                return Err(format!("`this` means something else on line {line}"));
            }
            return Ok(Vec::new());
        };
        if self.facts.arguments {
            return Err("it uses `this` or `arguments`".into());
        }
        let callee = call.expression().map(ast::skip_parentheses).filter(|c| c.kind() == Kind::PropertyAccessExpression);
        let object = callee.and_then(|c| c.expression()).ok_or_else(|| format!("line {line} uses it without calling it"))?;
        if self.facts.private_names && ast::find_ancestor(call, |n| n == class).is_none() {
            return Err(format!("line {line} is outside the class, and it uses private members"));
        }
        if object.kind() == Kind::ThisKeyword {
            let home = Some(container(call)).filter(|c| c.parent() == Some(class) && ast::is_static(*c) == ast::is_static(self.declaration));
            if self.facts.super_ && home.is_none_or(|c| c.kind() == Kind::Constructor) {
                return Err(format!("`super` means something else on line {line}"));
            }
            return Ok(Vec::new());
        }
        if object.kind() == Kind::SuperKeyword {
            return Err(format!("line {line} calls it through `super`"));
        }
        if self.facts.super_ || self.this.iter().any(|t| t.kind() == Kind::ThisType) || uses && self.this.is_empty() {
            return Err(format!("`this` means something else on line {line}"));
        }
        if self.this.is_empty() {
            return if reads(object) { Ok(Vec::new()) } else { Err(format!("line {line} computes what it calls it on")) };
        }
        if object.kind() != Kind::Identifier || !constant(f, object) {
            return Err(format!("line {line} calls it on something that is not a constant, and it uses `this`"));
        }
        let name = f.slice(object);
        if self.declared.iter().any(|d| d == name) {
            return Err(format!("`{name}` means something else inside it"));
        }
        Ok(self.this.iter().map(|t| Edit { at: f.start(*t)..f.end(*t), text: name.into() }).collect())
    }

    /// Whether the names in the function's code mean the same at a call.
    fn names_at(&self, f: &mut File, facts: &Facts, call: P<Node>, line: usize) -> Result<(), Refusal> {
        for x in &facts.uses {
            let inside = scope::declarations(f, x.symbol).any(|d| self.function.contains(Some(d)));
            if x.symbol.flags().intersects(SymbolFlags::TypeParameter) && inside {
                let own = scope::declarations(f, x.symbol).any(|d| d.parent() == Some(self.function));
                if own {
                    return Err("it uses its type parameters".into());
                }
            }
            if !inside && !visible(f, x.symbol, x.node.text(), call) {
                return Err(format!("`{}` means something else on line {line}", x.node.text()));
            }
        }
        Ok(())
    }

    /// A parameter's symbol, and where it is used.
    fn uses(&self, f: &mut File, name: P<Node>) -> Result<(P<Symbol>, Vec<&scope::Use>), Refusal> {
        let symbol = f.checker.get_symbol_at_location_exported(name).ok_or("a parameter has no name")?;
        Ok((symbol, self.facts.of_symbol(symbol).collect()))
    }

    /// The call becomes the expression.
    fn as_expression(&self, f: &mut File, value: P<Node>, call: P<Node>, target: P<Node>, line: usize, this: &[Edit]) -> Result<Edit, Refusal> {
        let statement = target.parent().is_some_and(|p| p.kind() == Kind::ExpressionStatement);
        if !self.returns && !statement {
            return Err(format!("line {line} uses its result, which is always `undefined`"));
        }
        let plain = |p: &P<Node>| p.initializer().is_none() && p.name().is_some_and(|n| n.kind() == Kind::Identifier) && p.as_parameter_declaration().dot_dot_dot_token().is_none();
        if !self.parameters.iter().all(plain) {
            return Err("only plain parameters can be replaced".into());
        }
        let mut parameters = Vec::new();
        for p in &self.parameters {
            let (symbol, uses) = self.uses(f, p.name().expect("checked above"))?;
            if uses.iter().any(|u| u.write) {
                return Err(format!("it changes its parameter `{}`", symbol.name()));
            }
            parameters.push((symbol, uses));
        }
        // `x => g(x)`: the arguments happen in the same order, right before `g`.
        let order: Vec<P<Node>> = parameters.iter().flat_map(|(_, u)| u.iter().map(|u| u.node)).collect();
        let forwards = value.kind() == Kind::CallExpression
            && value.expression().is_some_and(reads)
            && value.arguments().iter().all(|a| scope::is_plain(*a))
            && parameters.iter().all(|(_, u)| u.len() == 1 && !u[0].nested)
            && order.windows(2).all(|w| w[0].pos() < w[1].pos())
            && order.iter().all(|u| value.arguments().contains(u));
        let arguments = call.arguments();
        if arguments.len() > parameters.len() {
            return Err(format!("the arguments on line {line} don't match the parameters"));
        }
        let mut edits: Vec<Edit> = this.iter().map(|e| Edit { at: e.at.clone(), text: e.text.clone() }).collect();
        for (i, (symbol, uses)) in parameters.iter().enumerate() {
            let a = arguments.get(i).copied();
            let once = uses.len() == 1 && !uses[0].nested && scope::is_pure(value) && always(uses[0].node, value);
            let pure = a.is_none_or(|a| scope::is_pure(a) && !order::has_getter(f, a));
            if !pure && !once && !forwards {
                return Err(format!("the argument for `{}` on line {line} has to be computed once, and first", symbol.name()));
            }
            if let Some(a) = a.filter(|a| uses.len() > 1 && !scope::is_plain(*a)) {
                return Err(format!("`{}` on line {line} would be made {} times", f.slice(a), uses.len()));
            }
            let fixed = a.is_none_or(|a| constant(f, a) && !self.captures(f, a, symbol.name(), uses));
            if uses.iter().any(|u| u.nested) && !fixed {
                return Err(format!("`{}` is used by a function inside it, which can run later", symbol.name()));
            }
            if self.told_apart(f, self.parameters[i], a, uses) {
                return Err(format!("`{}` gets a narrower type on line {line} than it is tested for", symbol.name()));
            }
            for u in uses {
                edits.push(put(f, u.node, a)?);
            }
        }
        // At most one argument that does something, unless they keep their order.
        if !forwards && arguments.iter().filter(|a| !scope::is_pure(**a)).count() > 1 {
            return Err(format!("the arguments on line {line} would be computed in another order"));
        }
        let code = self.expression(f, value, target, &edits);
        let code = format!("{}{code}", f.semicolon_before(target, &code));
        if let Some((t, name)) = self.type_for(f, target, value) {
            return Ok(Edit { at: f.end(name)..f.end(target), text: format!(": {t} = {code}") });
        }
        Ok(Edit { at: f.start(target)..f.end(target), text: code })
    }

    /// The function's value as it stands in the place of the call.
    fn expression(&self, f: &mut File, value: P<Node>, target: P<Node>, edits: &[Edit]) -> String {
        let code = render(f, value, edits, f.indent(f.start(target)));
        // What an async function returns is waited for.
        if self.is_async && value.kind() != Kind::AwaitExpression {
            let t = f.checker.get_type_at_location(value);
            if f.checker.get_awaited_type_exported(t) != Some(t) || t.flags().intersects(TypeFlags::Any | TypeFlags::Unknown) {
                let weak = ast::get_expression_precedence(value) < ast::OperatorPrecedence::Unary;
                return if weak { format!("await ({code})") } else { format!("await {code}") };
            }
        }
        let p = target.parent().unwrap_or(target);
        if parentheses(f, target, p, value) { format!("({code})") } else { code }
    }

    /// Whether `this` or a name in an argument means something else inside the function.
    fn captures(&self, f: &File, argument: P<Node>, parameter: &str, uses: &[&scope::Use]) -> bool {
        if argument.kind() == Kind::ThisKeyword {
            let home = |n| ast::get_this_container(n, false, false);
            return uses.iter().any(|u| ast::find_ancestor(u.node, |n| n == home(u.node) || n == self.function) != Some(self.function));
        }
        argument.kind() == Kind::Identifier && f.slice(argument) != parameter && self.declared.iter().any(|d| d == f.slice(argument))
    }

    /// The function's statements go before the statement with the call.
    fn as_statements(&self, f: &mut File, mut c: Call, call: P<Node>, taken: &mut Vec<(P<Node>, String)>) -> Result<Edit, Refusal> {
        let line = c.line;
        let place = place(f, c.target).ok_or_else(|| format!("line {line} calls it where no statements can stand before the call"))?;
        let (Place::Statement(s) | Place::Return(s) | Place::Arrow(s) | Place::Within(s)) = place;
        // A body without braces gets some.
        let braces = match place {
            Place::Arrow(_) => false,
            _ => match s.parent().map(|p| p.kind()) {
                Some(Kind::Block | Kind::SourceFile | Kind::ModuleBlock | Kind::CaseClause | Kind::DefaultClause) => false,
                Some(k) if k != Kind::LabeledStatement && matches!(s.kind(), Kind::ExpressionStatement | Kind::ReturnStatement | Kind::ThrowStatement) => true,
                _ => return Err(format!("line {line} calls it where no statements can stand before the call")),
            },
        };
        if self.early {
            let fits = match place {
                Place::Return(_) | Place::Arrow(_) => true,
                Place::Statement(s) => self.bare && scope::is_last_in_function(s),
                Place::Within(_) => false,
            };
            if !fits {
                return Err(format!("it returns early, so it can't stand in the middle of the code on line {line}"));
            }
        }
        if matches!(place, Place::Within(_)) && self.result.is_none() {
            return Err(format!("line {line} uses its result, which is always `undefined`"));
        }
        let tried = ast::find_ancestor(s, |n| n.kind() == Kind::TryStatement || ast::is_function_like(n)).is_some_and(|n| n.kind() == Kind::TryStatement);
        if self.is_async && tried && self.early {
            return Err(format!("line {line} catches its errors, and it returns early"));
        }
        let looped = ast::find_ancestor(s, |n| ast::is_iteration_statement(n, false) || ast::is_function_like(n)).is_some_and(|n| ast::is_iteration_statement(n, false));
        let is_var = |s: &P<Symbol>| {
            s.declarations().iter().any(|d| {
                let v = ast::get_root_declaration(*d);
                v.kind() == Kind::VariableDeclaration && !v.parent().is_some_and(|l| l.flags().intersects(NodeFlags::BlockScoped))
            })
        };
        if looped && let Some(v) = self.locals.iter().find(|l| is_var(l)) {
            return Err(format!("line {line} is in a loop, where `var {}` would keep its value", v.name()));
        }

        // Names that would clash get others.
        let mut block = match place {
            Place::Arrow(a) => a,
            _ => ast::get_enclosing_block_scope_container(s).unwrap_or(f.file.as_node()),
        };
        if self.locals.iter().any(is_var) {
            block = ast::get_containing_function(s).unwrap_or(f.file.as_node());
        }
        let mut names: Vec<(P<Symbol>, String)> = Vec::new();
        let parts = self.parts(f, &place, c.target);
        for p in parts.iter().flatten() {
            if let Part::Renamed(local, name) = p {
                names.push((*local, name.clone()));
            }
        }

        self.arguments(f, &mut c, call, block, &mut names, taken)?;
        let parameters: Vec<P<Symbol>> = self.locals.iter().copied().filter(|l| l.declarations().iter().any(|d| ast::get_root_declaration(*d).kind() == Kind::Parameter)).collect();
        for l in self.locals.iter().filter(|l| !parameters.contains(l)) {
            self.rename(f, *l, block, &mut names, taken);
        }
        for u in &self.facts.uses {
            if let Some((_, new)) = names.iter().find(|(s, _)| scope::same(*s, u.symbol)).filter(|(_, new)| new != u.node.text()) {
                c.edits.push(renamed(f, u.node, new));
            }
        }

        // The code.
        let start = f.start(s);
        let indent = f.indent(match place {
            Place::Arrow(a) => f.start(a.body().expect("an arrow function")),
            _ if braces => f.start(s.parent().expect("checked above")),
            _ => start,
        });
        let inner = if braces || matches!(place, Place::Arrow(_)) { format!("{indent}{}", f.unit) } else { indent.to_owned() };
        let returning = matches!(place, Place::Return(_) | Place::Arrow(_));
        let whole = returning && self.function.body().is_some_and(|b| b.kind() == Kind::Block);
        let kept = if whole || self.early { self.all } else { self.before };
        self.statements(f, kept, &c.edits, &inner, &mut c.lines);
        let semi = f.semi;
        match place {
            Place::Return(_) | Place::Arrow(_) if !whole => {
                let result = self.expression_alone(f, &c, &inner);
                c.lines.push(format!("return {result}{semi}"));
            }
            Place::Return(_) if !kept.last().is_some_and(|s| scope::exits(*s)) && !scope::is_last_in_function(s) => c.lines.push(format!("return{semi}")),
            Place::Statement(_) if !self.early => {
                if let Some(r) = self.result.filter(|r| !order::can_go(f, *r)) {
                    let code = self.expression_alone(f, &c, &inner);
                    let code = if code.starts_with('{') || r.kind() == Kind::FunctionExpression || code.starts_with("function") || code.starts_with("class") { format!("({code})") } else { code };
                    c.lines.push(format!("{code}{semi}"));
                }
            }
            _ => {}
        }
        let mut end = f.end(s);
        if let Place::Within(_) = place {
            if let Some(parts) = parts {
                // The rest is among the function's own statements.
                let keyword = s.kind() == Kind::VariableStatement && s.as_variable_statement().declaration_list.flags() & NodeFlags::BlockScoped == NodeFlags::Const;
                let keyword = if keyword { "const" } else { f.slice(s).split_whitespace().next().unwrap_or("let") };
                for p in parts {
                    if let Part::Declared(name, value) = p {
                        let code = if value.parent().is_some_and(|p| p.kind() == Kind::ShorthandPropertyAssignment) {
                            let edit = c.edits.iter().find(|e| e.at.start == f.start(value));
                            edit.map_or(f.slice(value).to_owned(), |e| e.text.strip_prefix(&format!("{}: ", f.slice(value))).unwrap_or(&e.text).to_owned())
                        } else {
                            render(f, value, &c.edits, &inner)
                        };
                        c.lines.push(format!("{keyword} {name} = {code}{semi}"));
                    }
                }
            } else {
                let value = self.result.expect("checked above");
                let mut code = self.expression(f, value, c.target, &c.edits);
                if braces && f.text[start..end].contains('\n') {
                    return Err(format!("line {line} calls it where no statements can stand before the call"));
                }
                code.insert_str(0, &f.text[start..f.start(c.target)]);
                if let Some((t, name)) = self.type_for(f, c.target, value) {
                    code.insert_str(f.end(name) - start, &format!(": {t}"));
                }
                if braces {
                    code.push_str(&f.text[f.end(c.target)..end]);
                } else {
                    end = f.end(c.target);
                }
                c.lines.push(code);
            }
        }
        let open = f.text[..start].trim_end();
        if f.semi.is_empty() {
            let mut previous = if open.is_empty() { ";".to_owned() } else { open[open.len() - 1..].to_owned() };
            for l in &mut c.lines {
                if l.starts_with(['(', '[', '`', '/', '+', '-']) && !l.starts_with("//") && !l.starts_with("/*") && !previous.ends_with([';', '{', '}']) {
                    l.insert(0, ';');
                }
                previous = l.trim_end().to_owned();
            }
        }
        let code = c.lines.join(&format!("\n{inner}"));
        Ok(match place {
            Place::Arrow(a) => {
                let body = a.body().expect("an arrow function");
                let code = if code.is_empty() { "{}".into() } else { format!("{{\n{inner}{code}\n{indent}}}") };
                Edit { at: f.start(body)..f.end(body), text: code }
            }
            _ if braces => {
                let from = if f.text[open.len()..start].trim().is_empty() { open.len() } else { start };
                let code = if code.is_empty() { " {}".into() } else { format!(" {{\n{inner}{code}\n{indent}}}") };
                Edit { at: from..end, text: code }
            }
            _ if code.is_empty() => removal(f, s),
            _ => Edit { at: start..end, text: code },
        })
    }

    /// `const x = f()`, where `f` ends in `return y`: `y` can be called `x` from the start. The
    /// same for `const { a, b } = f()` and `return { a, b: 1 }`. `None` where the declaration stays.
    fn parts(&self, f: &mut File, place: &Place, target: P<Node>) -> Option<Vec<Part>> {
        let Place::Within(s) = place else { return None };
        let d = target.parent().filter(|d| d.kind() == Kind::VariableDeclaration && d.type_node().is_none())?;
        let new = d.name()?;
        let list = d.parent()?;
        let alone = list.as_variable_declaration_list().declarations.nodes().len() == 1 && list.parent() == Some(*s) && s.kind() == Kind::VariableStatement;
        if !alone || s.modifier_flags().intersects(ModifierFlags::Export) || self.is_async && self.awaits_result(f) {
            return None;
        }
        let result = ast::skip_parentheses(self.result?);
        if new.kind() == Kind::Identifier {
            let local = self.takes(f, result, new, d)?;
            return Some(vec![Part::Renamed(local, f.slice(new).to_owned())]);
        }
        if new.kind() != Kind::ObjectBindingPattern || result.kind() != Kind::ObjectLiteralExpression {
            return None;
        }
        let mut wanted = Vec::new();
        for e in new.elements() {
            let b = e.as_binding_element();
            let key = e.property_name().or(e.name())?;
            let name = e.name().filter(|n| n.kind() == Kind::Identifier)?;
            if b.dot_dot_dot_token().is_some() || e.initializer().is_some() || key.kind() != Kind::Identifier {
                return None;
            }
            wanted.push((key.text(), name));
        }
        let mut out: Vec<Part> = Vec::new();
        for p in result.properties() {
            let key = p.name().filter(|n| matches!(n.kind(), Kind::Identifier | Kind::StringLiteral));
            let value = match p.kind() {
                Kind::PropertyAssignment => p.initializer()?,
                Kind::ShorthandPropertyAssignment => p.name()?,
                // What comes later wins over what is spread.
                Kind::SpreadAssignment if out.is_empty() && p.expression().is_some_and(scope::is_pure) => continue,
                _ => return None,
            };
            let key = key?;
            match wanted.iter().position(|(k, _)| *k == key.text()) {
                None if order::can_go(f, value) => {}
                None => return None,
                Some(i) => {
                    let (_, name) = wanted.remove(i);
                    let new = f.slice(name).to_owned();
                    let local = self.takes(f, value, name, d).filter(|l| !out.iter().any(|p| matches!(p, Part::Renamed(o, _) if scope::same(*o, *l))));
                    out.push(local.map_or(Part::Declared(new.clone(), value), |l| Part::Renamed(l, new)));
                }
            }
        }
        wanted.is_empty().then_some(out)
    }

    /// The local that a value is, if it can get the name of what it is assigned to.
    fn takes(&self, f: &mut File, value: P<Node>, new: P<Node>, d: P<Node>) -> Option<P<Symbol>> {
        if value.kind() != Kind::Identifier {
            return None;
        }
        let symbol = match value.parent() {
            Some(p) if p.kind() == Kind::ShorthandPropertyAssignment => f.checker.get_shorthand_assignment_value_symbol(Some(p)),
            _ => f.checker.get_symbol_at_location_exported(value),
        }?;
        let local = *self.locals.iter().find(|l| scope::same(**l, symbol))?;
        let [own] = local.declarations() else { return None };
        let v = ast::get_root_declaration(*own);
        let kind = |n: P<Node>| n.parent().map(|l| l.flags() & NodeFlags::BlockScoped);
        let fits = v.kind() == Kind::VariableDeclaration && (kind(v) == kind(d) || kind(d) == Some(NodeFlags::Const) && kind(v) == Some(NodeFlags::Let));
        if !fits || self.facts.of_symbol(local).any(|u| u.nested && u.write) {
            return None;
        }
        // `const a = []` gets its type from what is added, which functions inside don't see.
        let grows = !f.js && own.type_node().is_none() && own.initializer().is_none_or(|v| v.kind() == Kind::ArrayLiteralExpression && v.elements().is_empty());
        if grows && own.kind() == Kind::VariableDeclaration && let Some(s) = f.checker.get_symbol_at_location_exported(new) {
            let home = ast::get_containing_function(d);
            if f.checker.get_references_to_symbol_in_file(f.file, s).into_iter().any(|u| ast::get_containing_function(u) != home) {
                return None;
            }
        }
        let name = f.slice(new);
        (local.name() == name || !mentions(self.function, name)).then_some(local)
    }

    fn awaits_result(&self, f: &mut File) -> bool {
        self.result.is_some_and(|r| {
            let t = f.checker.get_type_at_location(r);
            t.flags().intersects(TypeFlags::Any | TypeFlags::Unknown) || f.checker.get_awaited_type_exported(t) != Some(t)
        })
    }

    /// The type that the function gave to what it returns, and the variable that needs it now.
    fn type_for(&self, f: &mut File, target: P<Node>, value: P<Node>) -> Option<(&'static str, P<Node>)> {
        let t = self.function.type_node().filter(|_| !f.js && !self.is_async)?;
        let d = target.parent().filter(|d| d.kind() == Kind::VariableDeclaration && d.type_node().is_none())?;
        let value = ast::skip_parentheses(value);
        let shaped = match value.kind() {
            Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression | Kind::ArrowFunction | Kind::FunctionExpression => true,
            Kind::NewExpression | Kind::CallExpression if value.type_arguments().is_empty() => {
                let t = f.checker.get_type_at_location(value);
                f.checker.type_to_string_exported(t).contains('<')
            }
            _ => false,
        };
        if !shaped {
            return None;
        }
        let facts = Facts::of(f, &[t]);
        self.names_at(f, &facts, d, 0).ok()?;
        Some((f.slice(t), d.name()?))
    }

    /// Whether TypeScript would see a test of a parameter as pointless with the argument in its
    /// place, or would no longer allow what the parameter's own type allows.
    fn told_apart(&self, f: &mut File, p: P<Node>, value: Option<P<Node>>, uses: &[&scope::Use]) -> bool {
        let Some(t) = p.type_node().filter(|_| !f.js) else { return false };
        let wanted = f.checker.get_type_from_type_node_exported(t);
        let own = value.map(|v| f.checker.get_type_at_location(v));
        // What was learnt of `(a as B).c` is forgotten at the next `(a as B).c`.
        if uses.len() > 1 && value.is_some_and(|v| matches!(ast::skip_parentheses(v).kind(), Kind::AsExpression | Kind::TypeAssertionExpression)) {
            return true;
        }
        let same = own.is_some_and(|o| f.checker.type_to_string_exported(o) == f.checker.type_to_string_exported(wanted));
        if same {
            return false;
        }
        // `any[]` allows anything of its elements.
        if text::mentions(&f.checker.type_to_string_exported(wanted), "any").next().is_some() {
            return true;
        }
        // `{ a: 1 }` can be given for `{ a: number; b?: number }`, but has no `b`.
        if let Some(o) = own.filter(|o| o.flags().intersects(TypeFlags::Object | TypeFlags::Union | TypeFlags::Intersection)) {
            let members = uses.iter().filter_map(|u| u.node.parent().filter(|p| p.kind() == Kind::PropertyAccessExpression && p.name() != Some(u.node))).filter_map(|p| p.name());
            if members.into_iter().any(|n| f.checker.get_property_of_type_exported(wanted, n.text()).is_some() && f.checker.get_property_of_type_exported(o, n.text()).is_none()) {
                return true;
            }
        }
        // `a.replace(/x/, m => ..)`: `m` has its type from `a`.
        let untyped = |a: P<Node>| matches!(a.kind(), Kind::ArrowFunction | Kind::FunctionExpression) && own_parameters(a).iter().any(|p| p.type_node().is_none());
        if own.is_some_and(|o| o.flags().intersects(TypeFlags::Any)) && uses.iter().any(|u| ast::find_ancestor(u.node, |n| n.kind() == Kind::CallExpression).is_some_and(|c| c.arguments().iter().any(|a| untyped(*a)))) {
            return true;
        }
        let logical = value.is_some_and(|v| matches!(v.kind(), Kind::TrueKeyword | Kind::FalseKeyword));
        let literal = value.is_none_or(|v| v.kind() != Kind::Identifier && v.kind() != Kind::ThisKeyword);
        let optional = p.as_parameter_declaration().question_token().is_some();
        uses.iter().any(|u| u.node.parent().is_some_and(|p| p.kind() == Kind::AsExpression)) || (literal || optional || wanted.flags().intersects(TypeFlags::Union | TypeFlags::Unknown)) && uses.iter().any(|u| tests(u.node, logical))
    }

    /// Gives each parameter its argument: in its place, or as a variable of its own.
    fn arguments(&self, f: &mut File, c: &mut Call, call: P<Node>, block: P<Node>, names: &mut Vec<(P<Symbol>, String)>, taken: &mut Vec<(P<Node>, String)>) -> Result<(), Refusal> {
        let line = c.line;
        let arguments = call.arguments();
        let rest = |p: P<Node>| p.as_parameter_declaration().dot_dot_dot_token().is_some();
        for (i, &p) in self.parameters.iter().enumerate() {
            let name = p.name().ok_or("a parameter has no name")?;
            let given = arguments.get(i).copied().filter(|_| !rest(p));
            if let (Some(_), Some(a)) = (p.initializer(), given) {
                let t = f.checker.get_type_at_location(a);
                if may_be_undefined(f, t, a) {
                    return Err(format!("the argument for `{}` on line {line} may be `undefined`, which stands for the default", f.slice(name)));
                }
            }
            let value = given.or(p.initializer());
            if given.is_none() && let Some(v) = p.initializer() {
                let facts = Facts::of(f, &[v]);
                let mut this = Vec::new();
                own_this(v, &mut this);
                let own = facts.uses.iter().any(|u| scope::declarations(f, u.symbol).any(|d| self.function.contains(Some(d)) && !v.contains(Some(d))));
                if own || !this.is_empty() || facts.arguments || facts.super_ {
                    return Err(format!("the default of `{}` depends on other parameters", f.slice(name)));
                }
                self.names_at(f, &facts, call, line)?;
            }
            if name.kind() == Kind::Identifier {
                let (symbol, uses) = self.uses(f, name)?;
                let written = uses.iter().any(|u| u.write);
                if uses.is_empty() {
                    let does = if rest(p) { arguments.iter().skip(i).copied().collect() } else { given.into_iter().collect::<Vec<_>>() };
                    for a in does {
                        if !order::can_go(f, a) {
                            c.lines.push(format!("{}{}", f.slice(a), f.semi));
                        }
                    }
                    continue;
                }
                let needs_name = |f: &File, u: P<Node>| {
                    let same = value.is_some_and(|v| f.slice(v) == f.slice(u));
                    let named = value.is_some_and(|v| v.kind() == Kind::Identifier);
                    ast::is_jsx_tag_name(u) && !same || ast::is_part_of_type_query(u) && !named
                };
                let fixed = !rest(p) && !written && value.is_none_or(|v| constant(f, v) && !self.captures(f, v, symbol.name(), &uses));
                if fixed && !uses.iter().any(|u| needs_name(f, u.node)) && !self.told_apart(f, p, value, &uses) {
                    for u in uses {
                        c.edits.push(put(f, u.node, value)?);
                    }
                    continue;
                }
                let new = self.rename(f, symbol, block, names, taken);
                let keyword = if written { "let" } else { "const" };
                self.declare(f, c, call, p, i, keyword, &new, value)?;
                continue;
            }
            // `{ a, b: [c] }`
            let facts = Facts::of(f, &[name]);
            self.names_at(f, &facts, call, line)?;
            let mut edits = Vec::new();
            let mut written = false;
            for u in &facts.uses {
                if !scope::names(u.node, u.symbol) && scope::declarations(f, u.symbol).any(|d| self.function.contains(Some(d)) && !name.contains(Some(d))) {
                    return Err(format!("the default of `{}` depends on other parameters", f.slice(name)));
                }
                if let Some(l) = self.locals.iter().copied().find(|l| scope::same(*l, u.symbol)) {
                    let new = self.rename(f, l, block, names, taken);
                    written |= self.facts.of_symbol(l).any(|u| u.write);
                    if new != u.node.text() {
                        edits.push(renamed(f, u.node, &new));
                    }
                }
            }
            let pattern = render(f, name, &edits, f.indent(f.start(call)));
            self.declare(f, c, call, p, i, if written { "let" } else { "const" }, &pattern, value)?;
        }
        for a in arguments.iter().skip(self.parameters.len()).filter(|_| !self.parameters.last().is_some_and(|p| rest(*p))) {
            if !order::can_go(f, *a) {
                c.lines.push(format!("{}{}", f.slice(*a), f.semi));
            }
        }
        Ok(())
    }

    /// `const a: number = <the argument>`
    #[allow(clippy::too_many_arguments)]
    fn declare(&self, f: &mut File, c: &mut Call, call: P<Node>, p: P<Node>, i: usize, keyword: &str, new: &str, value: Option<P<Node>>) -> Result<(), Refusal> {
        let given = call.arguments().get(i).copied();
        let is_rest = p.as_parameter_declaration().dot_dot_dot_token().is_some();
        let code = if is_rest {
            let all: Vec<&str> = call.arguments().iter().skip(i).map(|a| f.slice(*a)).collect();
            format!("[{}]", all.join(", "))
        } else {
            value.map_or("undefined", |v| f.slice(v)).to_owned()
        };
        let mut annotation = String::new();
        let mut cast = false;
        let name = p.name().ok_or("a parameter has no name")?;
        if let Some(t) = p.type_node().filter(|_| !f.js) {
            let wanted = f.checker.get_type_from_type_node_exported(t);
            let own = value.map(|v| f.checker.get_type_at_location(v));
            let same = own.is_some_and(|o| f.checker.type_to_string_exported(o) == f.checker.type_to_string_exported(wanted));
            let contextual = value.is_none_or(|v| matches!(ast::skip_parentheses(v).kind(), Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression | Kind::ArrowFunction | Kind::FunctionExpression));
            if is_rest || !same || contextual || keyword == "let" {
                let facts = Facts::of(f, &[t]);
                self.names_at(f, &facts, call, c.line)?;
                // `const a: string | number = 1` would be a number from there on.
                if name.kind() == Kind::Identifier && !is_rest {
                    let (_, uses) = self.uses(f, name)?;
                    cast = self.told_apart(f, p, value, &uses) && (wanted.flags().intersects(TypeFlags::Union) || p.as_parameter_declaration().question_token().is_some());
                    cast |= keyword == "let" && value.is_none();
                }
                let optional = p.as_parameter_declaration().question_token().is_some() && (given.is_none() || own.is_some_and(|o| !f.checker.is_type_assignable_to_exported(o, wanted)) || keyword == "let");
                annotation = match (optional, matches!(t.kind(), Kind::FunctionType | Kind::ConstructorType | Kind::ConditionalType)) {
                    (true, true) => format!(": ({}) | undefined", f.slice(t)),
                    (true, false) => format!(": {} | undefined", f.slice(t)),
                    (false, true) if cast => format!(": ({})", f.slice(t)),
                    _ => format!(": {}", f.slice(t)),
                };
            }
        }
        c.lines.push(match annotation.strip_prefix(": ") {
            Some(t) if cast => {
                let weak = value.is_some_and(|v| ast::get_expression_precedence(v) <= ast::OperatorPrecedence::Relational);
                let code = if weak { format!("({code})") } else { code };
                format!("{keyword} {new} = {code} as {t}{}", f.semi)
            }
            _ => format!("{keyword} {new}{annotation} = {code}{}", f.semi),
        });
        Ok(())
    }

    /// The name a local gets among the caller's.
    fn rename(&self, f: &mut File, local: P<Symbol>, block: P<Node>, names: &mut Vec<(P<Symbol>, String)>, taken: &mut Vec<(P<Node>, String)>) -> String {
        if let Some((_, n)) = names.iter().find(|(s, _)| scope::same(*s, local)) {
            return n.clone();
        }
        let base = local.name().to_owned();
        let used = |taken: &[(P<Node>, String)], n: &str| taken.iter().any(|(b, t)| t == n && (b.contains(Some(block)) || block.contains(Some(*b))));
        let mut name = base.clone();
        if used(taken, &name) || self.clashes(f, block, &name) {
            name = (1..).map(|i| format!("{base}{i}")).find(|n| !f.file.has_identifier(n) && !used(taken, n)).expect("some number is free");
        }
        taken.push((block, name.clone()));
        names.push((local, name.clone()));
        name
    }

    /// Whether a new name in a block would be declared twice, or take the place of another there.
    fn clashes(&self, f: &mut File, block: P<Node>, name: &str) -> bool {
        let mut found = Vec::new();
        scope::walk(block, &mut |n| {
            if n == self.declaration {
                return false;
            }
            if n.kind() == Kind::Identifier && n.text() == name && !is_member(n) {
                found.push(n);
            }
            true
        });
        found.into_iter().any(|n| {
            let symbol = match n.parent() {
                Some(p) if p.kind() == Kind::ShorthandPropertyAssignment => f.checker.get_shorthand_assignment_value_symbol(Some(p)),
                _ => f.checker.get_symbol_at_location_exported(n),
            };
            let Some(symbol) = symbol else { return true };
            let own: Vec<P<Node>> = scope::declarations(f, symbol).collect();
            own.is_empty()
                || own.into_iter().any(|d| {
                    let v = ast::get_root_declaration(d);
                    let scope = ast::get_enclosing_block_scope_container(v);
                    let var = v.kind() == Kind::VariableDeclaration && !v.parent().is_some_and(|l| l.flags().intersects(NodeFlags::BlockScoped));
                    let nested = ast::get_containing_function(v) != ast::get_containing_function(block) && !ast::is_function_like(block);
                    scope == Some(block) || !block.contains(Some(d)) || var && !nested
                })
        })
    }

    fn expression_alone(&self, f: &mut File, c: &Call, indent: &str) -> String {
        self.result.map_or_else(String::new, |r| {
            let code = render(f, r, &c.edits, indent);
            if r.kind() == Kind::BinaryExpression && r.as_binary_expression().operator_token.kind() == Kind::CommaToken { format!("({code})") } else { code }
        })
    }

    /// Statements with the comments around them.
    fn statements(&self, f: &File, statements: &[P<Node>], edits: &[Edit], indent: &str, lines: &mut Vec<String>) {
        let Some(body) = self.function.body().filter(|b| b.kind() == Kind::Block) else { return };
        let mut from = f.start(body) + 1;
        for (i, &s) in statements.iter().enumerate() {
            let before = comments(f, from..f.start(s), i == 0, indent, lines);
            lines.push(format!("{before}{}", render(f, s, edits, indent)));
            from = f.end(s);
        }
        let end = self.all.get(statements.len()).map_or(f.end(body) - 1, |s| f.start(*s));
        let before = comments(f, from..end, statements.is_empty(), indent, lines);
        if !before.is_empty() {
            lines.push(before.trim_end().to_owned());
        }
    }
}

/// Takes over the comments between two statements. Returns what stands right before the second.
fn comments(f: &File, gap: Range<usize>, first: bool, indent: &str, lines: &mut Vec<String>) -> String {
    let to = gap.end;
    let gap = &f.text[gap];
    // `a(); // about a`
    let (beside, rest) = gap.split_once('\n').unwrap_or(("", gap));
    if !beside.trim().is_empty() {
        match lines.last_mut().filter(|_| !first) {
            Some(l) => *l = format!("{l} {}", beside.trim()),
            None => lines.push(beside.trim().to_owned()),
        }
    }
    let comment = rest.trim();
    let blank = rest.split_once('\n').is_some_and(|(l, _)| l.trim().is_empty());
    let more = !comment.is_empty() || !f.text[to..].starts_with('}');
    if blank && !first && more && let Some(l) = lines.last_mut() {
        l.push('\n');
    }
    if comment.is_empty() {
        return String::new();
    }
    let comment = f.reindent(comment, &[], f.indent(to), indent);
    if rest.trim_end_matches([' ', '\t']).ends_with('\n') {
        lines.push(comment);
        return String::new();
    }
    format!("{comment} ")
}

/// Refuses methods that something else can call or replace.
fn method_is_known(f: &mut File, class: P<Node>, d: P<Node>, n: P<Node>) -> Result<(), Refusal> {
    let decorated = |n: P<Node>| n.modifiers().is_some_and(|m| m.nodes().iter().any(|m| m.kind() == Kind::Decorator));
    if decorated(d) {
        return Err("its decorator can use it in ways that are not visible here".into());
    }
    if n.kind() == Kind::PrivateIdentifier || d.modifier_flags().intersects(ModifierFlags::Private) {
        return Ok(());
    }
    let name = n.text();
    if matches!(name, "toString" | "toLocaleString" | "valueOf" | "toJSON" | "then" | "constructor") {
        return Err("JavaScript itself calls it".into());
    }
    for h in [Kind::ExtendsKeyword, Kind::ImplementsKeyword] {
        for &t in ast::get_heritage_elements(class, h) {
            let t = f.checker.get_type_at_location(t);
            if ast::is_static(d) || t.flags().intersects(TypeFlags::Any) || f.checker.get_property_of_type_exported(t, name).is_some() {
                return Err("another class or an interface asks for it".into());
            }
        }
    }
    let outside = "the class is exported, so it can be called from outside";
    if class.modifier_flags().intersects(ModifierFlags::Export) || class.kind() == Kind::ClassExpression || decorated(class) {
        return Err(outside.into());
    }
    let symbol = class.name().and_then(|n| f.checker.get_symbol_at_location_exported(n));
    let uses = symbol.map_or_else(Vec::new, |s| f.checker.get_references_to_symbol_in_file(f.file, s));
    let plain = |u: &P<Node>| {
        let Some(p) = u.parent() else { return false };
        p == class || p.kind() == Kind::NewExpression && p.expression() == Some(*u) || p.kind() == Kind::PropertyAccessExpression && p.expression() == Some(*u) || ast::is_part_of_type_node(*u)
    };
    // `export { A }`, `module.exports = A`, `class B extends A`, `register(A)`
    if uses.iter().all(plain) { Ok(()) } else { Err("its class is used in other ways than `new`, which can lead to calls that are not visible here".into()) }
}

/// Where statements can stand before a call, if nothing that matters happens before it.
fn place(f: &mut File, target: P<Node>) -> Option<Place> {
    let mut n = target;
    while let Some(p) = n.parent().filter(|p| p.kind() == Kind::ParenthesizedExpression) {
        n = p;
    }
    match n.parent()? {
        p if p.kind() == Kind::ExpressionStatement => return Some(Place::Statement(p)),
        p if p.kind() == Kind::ReturnStatement => return Some(Place::Return(p)),
        p if p.kind() == Kind::ArrowFunction && p.body() == Some(n) => return Some(Place::Arrow(p)),
        _ => {}
    }
    let mut n = target;
    loop {
        let p = n.parent()?;
        let first = match p.kind() {
            Kind::ParenthesizedExpression | Kind::AsExpression | Kind::SatisfiesExpression | Kind::NonNullExpression | Kind::AwaitExpression | Kind::TypeOfExpression | Kind::VoidExpression | Kind::SpreadElement | Kind::TemplateSpan => true,
            Kind::PrefixUnaryExpression => !matches!(p.as_prefix_unary_expression().operator, Kind::PlusPlusToken | Kind::MinusMinusToken),
            Kind::PropertyAssignment => p.initializer() == Some(n) && p.name().is_some_and(|n| n.kind() != Kind::ComputedPropertyName),
            Kind::PropertyAccessExpression => true,
            Kind::ElementAccessExpression => p.expression() == Some(n) || !ast::is_optional_chain(p) && p.expression().is_some_and(|e| constant(f, e)),
            Kind::CallExpression | Kind::NewExpression if p.expression() == Some(n) => true,
            Kind::CallExpression | Kind::NewExpression => {
                !ast::is_optional_chain(p) && p.expression().is_some_and(reads) && p.arguments().iter().take_while(|a| **a != n).all(|a| constant(f, *a))
            }
            Kind::BinaryExpression => {
                let b = p.as_binary_expression();
                let operator = b.operator_token.kind();
                let sometimes = matches!(operator, Kind::AmpersandAmpersandToken | Kind::BarBarToken | Kind::QuestionQuestionToken);
                let simple = |f: &mut File, t: P<Node>| match t.kind() {
                    Kind::Identifier => true,
                    Kind::PropertyAccessExpression => t.expression().is_some_and(|e| constant(f, e)),
                    _ => false,
                };
                b.left == n || !sometimes && if ast::is_assignment_expression(p, false) { operator == Kind::EqualsToken && simple(f, b.left) } else { constant(f, b.left) }
            }
            Kind::ConditionalExpression => p.as_conditional_expression().condition == n,
            Kind::TemplateExpression => p.as_template_expression().template_spans.nodes().iter().take_while(|s| **s != n).all(|s| s.expression().is_some_and(|e| constant(f, e))),
            Kind::ArrayLiteralExpression => p.elements().iter().take_while(|e| **e != n).all(|e| constant(f, *e)),
            Kind::ObjectLiteralExpression => p.properties().iter().take_while(|e| **e != n).all(|e| e.kind() == Kind::PropertyAssignment && e.initializer().is_some_and(|v| constant(f, v))),
            Kind::VariableDeclaration => {
                let list = p.parent().filter(|l| l.kind() == Kind::VariableDeclarationList)?;
                let s = list.parent().filter(|s| s.kind() == Kind::VariableStatement)?;
                return (list.as_variable_declaration_list().declarations.nodes().first() == Some(&p)).then_some(Place::Within(s));
            }
            Kind::ExpressionStatement | Kind::ReturnStatement | Kind::ThrowStatement | Kind::IfStatement | Kind::SwitchStatement | Kind::ForOfStatement | Kind::ForInStatement => {
                return (p.expression() == Some(n)).then_some(Place::Within(p));
            }
            _ => false,
        };
        if !first {
            return None;
        }
        n = p;
    }
}

/// Whether an expression has the same value wherever it stands: a literal, or a name that never changes.
fn constant(f: &mut File, n: P<Node>) -> bool {
    match n.kind() {
        Kind::StringLiteral | Kind::NumericLiteral | Kind::BigIntLiteral | Kind::NoSubstitutionTemplateLiteral | Kind::TrueKeyword | Kind::FalseKeyword | Kind::NullKeyword | Kind::ThisKeyword => true,
        Kind::PrefixUnaryExpression => n.as_prefix_unary_expression().operator == Kind::MinusToken && n.as_prefix_unary_expression().operand.kind() == Kind::NumericLiteral,
        Kind::Identifier => {
            let Some(symbol) = f.checker.get_symbol_at_location_exported(n) else { return false };
            if f.checker.is_undefined_symbol(symbol) {
                return true;
            }
            if f.checker.is_arguments_symbol(symbol) {
                return false;
            }
            let uses = f.checker.get_references_to_symbol_in_file(f.file, symbol);
            !uses.into_iter().any(|u| ast::is_write_access(u) && !scope::names(u, symbol))
        }
        _ => false,
    }
}

/// Puts an argument in the place of a parameter.
fn put(f: &File, u: P<Node>, argument: Option<P<Node>>) -> Result<Edit, Refusal> {
    let mut text = argument.map_or("undefined", |a| f.slice(a)).to_owned();
    let p = u.parent().unwrap_or(u);
    if ast::is_jsx_tag_name(u) && text != f.slice(u) {
        return Err(format!("`{}` is the name of an element", f.slice(u)));
    }
    if argument.is_some_and(|a| parentheses(f, u, p, a)) {
        text = format!("({text})");
    }
    if p.kind() == Kind::ShorthandPropertyAssignment && text != f.slice(u) {
        text = format!("{}: {text}", f.slice(u));
    }
    Ok(Edit { at: f.start(u)..f.end(u), text })
}

pub fn renamed(f: &File, u: P<Node>, name: &str) -> Edit {
    let short = u.parent().is_some_and(|p| match p.kind() {
        Kind::ShorthandPropertyAssignment => p.name() == Some(u),
        Kind::BindingElement => {
            let rest = p.as_binding_element().dot_dot_dot_token().is_some();
            p.name() == Some(u) && p.property_name().is_none() && !rest && p.parent().is_some_and(|p| p.kind() == Kind::ObjectBindingPattern)
        }
        _ => false,
    });
    let text = if short { format!("{}: {name}", f.slice(u)) } else { name.to_owned() };
    Edit { at: f.start(u)..f.end(u), text }
}

/// The code of a node with some places replaced, moved to another indentation.
fn render(f: &File, n: P<Node>, edits: &[Edit], indent: &str) -> String {
    render_all(f, &[n], f.start(n)..f.end(n), edits, indent)
}

/// The same for a range that lies in some nodes.
pub fn render_all(f: &File, nodes: &[P<Node>], range: Range<usize>, edits: &[Edit], indent: &str) -> String {
    let mut all: Vec<(Range<usize>, &str)> = edits.iter().filter(|e| range.start <= e.at.start && e.at.end <= range.end).map(|e| (e.at.clone(), e.text.as_str())).collect();
    let from = f.indent(range.start);
    let literal = f.literal_lines(nodes, &range);
    let code = &f.text[range.clone()];
    for (i, _) in code.match_indices('\n').filter(|(i, _)| !literal.contains(&(i + 1))) {
        let line = code[i + 1..].split('\n').next().unwrap_or("");
        let space = line.len() - line.trim_start_matches([' ', '\t']).len();
        if line.trim().is_empty() {
            continue;
        }
        let old = if line.starts_with(from) { from.len() } else { space };
        let start = range.start + i + 1;
        all.push((start..start + old, indent));
    }
    all.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(code.len());
    let mut done = range.start;
    for (r, t) in all {
        out += &f.text[done..r.start];
        out += t;
        done = r.end;
    }
    out + &f.text[done..range.end]
}

/// Each `this` that the code around decides about.
fn own_this(n: P<Node>, out: &mut Vec<P<Node>>) {
    scope::walk(n, &mut |n| {
        if matches!(n.kind(), Kind::ThisKeyword | Kind::ThisType) {
            out.push(n);
        }
        !(ast::is_class_like(n) || ast::is_function_like(n) && n.kind() != Kind::ArrowFunction)
    });
}

/// `a.name`, `{ name: 1 }`: not the variable `name`.
pub fn is_member(n: P<Node>) -> bool {
    n.parent().is_some_and(|p| match p.kind() {
        Kind::PropertyAccessExpression | Kind::PropertyAssignment | Kind::JsxAttribute | Kind::PropertySignature | Kind::MethodSignature | Kind::EnumMember => p.name() == Some(n),
        Kind::QualifiedName => p.as_qualified_name().right == n,
        Kind::BindingElement => p.property_name() == Some(n),
        _ => ast::is_class_element(p) && p.name() == Some(n),
    })
}

fn mentions(n: P<Node>, name: &str) -> bool {
    let mut found = false;
    scope::walk(n, &mut |n| {
        found |= n.kind() == Kind::Identifier && n.text() == name && !is_member(n);
        !found
    });
    found
}

/// Whether the type of a value matters to TypeScript in this place: `typeof a`, `a === 1`, `if (a)`.
fn tests(u: P<Node>, is_boolean: bool) -> bool {
    let mut n = u;
    while let Some(p) = n.parent() {
        match p.kind() {
            Kind::ParenthesizedExpression | Kind::PropertyAccessExpression if p.expression() == Some(n) => n = p,
            Kind::NonNullExpression | Kind::AsExpression | Kind::SatisfiesExpression | Kind::SwitchStatement => return p.expression() == Some(n),
            Kind::TypeOfExpression => return true,
            Kind::PrefixUnaryExpression => return p.as_prefix_unary_expression().operator == Kind::ExclamationToken && !is_boolean,
            Kind::IfStatement | Kind::WhileStatement | Kind::DoStatement => return p.expression() == Some(n) && !is_boolean,
            Kind::ConditionalExpression => return p.as_conditional_expression().condition == n && !is_boolean,
            Kind::BinaryExpression => {
                return match p.as_binary_expression().operator_token.kind() {
                    Kind::EqualsEqualsToken | Kind::EqualsEqualsEqualsToken | Kind::ExclamationEqualsToken | Kind::ExclamationEqualsEqualsToken | Kind::InstanceOfKeyword | Kind::InKeyword | Kind::QuestionQuestionToken => true,
                    Kind::AmpersandAmpersandToken | Kind::BarBarToken => !is_boolean,
                    _ => false,
                };
            }
            _ => return ast::is_optional_chain(p) && p.expression() == Some(n),
        }
    }
    false
}

fn may_be_undefined(f: &mut File, t: P<tsrs_checker::Type>, a: P<Node>) -> bool {
    if scope::is_plain(a) && !matches!(a.kind(), Kind::Identifier | Kind::VoidExpression | Kind::ConditionalExpression | Kind::BinaryExpression | Kind::ParenthesizedExpression) {
        return false;
    }
    if matches!(a.kind(), Kind::ArrowFunction | Kind::FunctionExpression | Kind::ObjectLiteralExpression | Kind::ArrayLiteralExpression | Kind::NewExpression) {
        return false;
    }
    let options = f.program.options();
    let open = TypeFlags::Any | TypeFlags::Unknown | TypeFlags::Undefined | TypeFlags::Void | TypeFlags::TypeParameter;
    !options.get_strict_option_value(options.strict_null_checks) || t.flags().intersects(open) || f.checker.remove_missing_or_undefined_type_exported(t) != t
}

/// Whether evaluating the whole always evaluates this part.
fn always(n: P<Node>, whole: P<Node>) -> bool {
    let sometimes = |p: P<Node>| {
        let logical = p.kind() == Kind::BinaryExpression && matches!(p.as_binary_expression().operator_token.kind(), Kind::AmpersandAmpersandToken | Kind::BarBarToken | Kind::QuestionQuestionToken);
        logical || p.kind() == Kind::ConditionalExpression || ast::is_optional_chain(p)
    };
    let mut p = n;
    while p != whole {
        let Some(up) = p.parent() else { return false };
        if sometimes(up) {
            return false;
        }
        p = up;
    }
    true
}
