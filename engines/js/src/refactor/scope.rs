//! What a piece of code consists of, and what it uses and declares.

use super::{File, Refusal};
use std::ops::Range;
use tsrs_ast::{self as ast, Kind, ModifierFlags, Node, NodeFlags, Symbol, SymbolFlags};
use tsrs_core::P;

/// Visits a node and everything below it while `f` says so.
pub fn walk(n: P<Node>, f: &mut impl FnMut(P<Node>) -> bool) {
    // Types that JSDoc comments give to JavaScript appear as nodes, away from their place.
    if n.flags().intersects(NodeFlags::Reparsed) || !f(n) {
        return;
    }
    for c in n.iter_children() {
        walk(c, f);
    }
}

pub enum Picked {
    Expression(P<Node>),
    Statements(Vec<P<Node>>),
}

/// The code a range stands for.
pub struct Selection {
    pub picked: Picked,
    /// Its text, with the comments that were selected.
    pub range: Range<usize>,
}

impl Selection {
    /// `None` when the range is empty.
    pub fn of(f: &File, range: Range<usize>) -> Result<Option<Selection>, Refusal> {
        let picked = &f.text[range.clone()];
        let mut start = range.start + picked.len() - picked.trim_start().len();
        if start == 0 && f.text.starts_with("#!") {
            let rest = &f.text[f.line_end(0)..];
            start = f.text.len() - rest.trim_start().len();
        }
        let end = range.start + picked.trim_end().len();
        if start >= end {
            return Ok(None);
        }
        let mut n = f.file.as_node();
        loop {
            if !matches!(n.kind(), Kind::SourceFile | Kind::Block)
                && f.start(n) == start
                && f.end(n) == end
                && ast::is_expression_node(n)
                && n.parent().is_none_or(|p| p.kind() != Kind::ExpressionStatement)
            {
                return Ok(Some(Selection { picked: Picked::Expression(n), range: start..end }));
            }
            // The only statement of an `if` or a loop is in no list.
            let ends = f.end(n) == end || f.end(n) == end + 1 && f.text[end..].starts_with(';');
            if n.kind() != Kind::Block && ast::is_statement(n) && f.start(n) == start && ends {
                return Ok(Some(Selection { picked: Picked::Statements(vec![n]), range: start..f.end(n) }));
            }
            if n.can_have_statements() || matches!(n.kind(), Kind::CaseClause | Kind::DefaultClause) {
                // A `@typedef` in a comment appears as a statement, too.
                let touched: Vec<_> = n.statements().iter().copied().filter(|&s| !s.flags().intersects(NodeFlags::Reparsed) && f.end(s) > start && f.start(s) < end).collect();
                if let (Some(&first), Some(&last)) = (touched.first(), touched.last()) {
                    // Braces or a `case` that were selected too stay where they are.
                    let list = n.statement_list().map_or(start..end, |l| super::offset(l.pos())..super::offset(l.end()));
                    let trim = |from: usize| from + f.text[from..].len() - f.text[from..].trim_start().len();
                    let (start, end) = (if start < list.start { trim(list.start) } else { start }, end.min(list.end));
                    // The range can begin in the middle of a comment.
                    let before = &f.text[super::offset(first.pos()).min(start)..start];
                    let in_comment = before.rfind("/*").is_some_and(|i| !before[i..].contains("*/")) && start < f.start(first);
                    let start = if in_comment { f.start(first) } else { start };
                    // The types that comments declare stay, others can use them.
                    let types = n.statements().iter().filter(|s| s.flags().intersects(NodeFlags::Reparsed)).map(|&s| super::offset(s.end()));
                    let types = types.filter(|&e| start < e && e < f.start(first)).max();
                    let start = types.and_then(|e| f.text[e..].find("*/").map(|i| trim(e + i + 2))).filter(|&s| s <= f.start(first)).unwrap_or(start);
                    let whole = start <= f.start(first) && (end >= f.end(last) || f.end(last) == end + 1 && f.text[end..].starts_with(';'));
                    if whole {
                        let declares = |s: &&P<Node>| s.flags().intersects(NodeFlags::Reparsed) && super::offset(s.pos()) >= start && super::offset(s.end()) <= f.end(last);
                        if n.statements().iter().any(|s| declares(&s)) {
                            return Err("a comment in it declares types for the whole file".into());
                        }
                        let start = with_directive(f, start, first);
                        return Ok(Some(Selection { picked: Picked::Statements(touched), range: start..f.end(last) }));
                    }
                    if touched.len() > 1 {
                        return Err(cut(f, first, last));
                    }
                }
            }
            let inside = |c: &P<Node>| !c.flags().intersects(NodeFlags::Reparsed) && f.start(*c) <= start && f.end(*c) >= end;
            match n.iter_children().into_iter().find(inside) {
                Some(c) => n = c,
                None => break,
            }
        }
        let around = ast::find_ancestor(n, |n| ast::is_statement(n) || ast::is_class_like(n));
        Err(around.map_or_else(|| "select whole statements or one whole expression".into(), |s| cut(f, s, s)))
    }

    pub fn nodes(&self) -> &[P<Node>] {
        match &self.picked {
            Picked::Expression(n) => std::slice::from_ref(n),
            Picked::Statements(s) => s,
        }
    }

    pub fn first(&self) -> P<Node> {
        self.nodes()[0]
    }

    pub fn last(&self) -> P<Node> {
        self.nodes()[self.nodes().len() - 1]
    }

    pub fn has(&self, n: P<Node>) -> bool {
        self.nodes().iter().any(|s| s.pos() <= n.pos() && n.end() <= s.end())
    }
}

/// A `// @ts-expect-error` goes where the line after it goes.
fn with_directive(f: &File, start: usize, first: P<Node>) -> usize {
    let line = f.line_start(start);
    let before = f.line_start(line.saturating_sub(1));
    let comment = f.text[before..line].trim();
    let directive = comment.starts_with("//") && (comment.contains("@ts-expect-error") || comment.contains("@ts-ignore"));
    if directive && before >= super::offset(first.pos()) { before + f.indent(before).len() } else { start }
}

fn cut(f: &File, first: P<Node>, last: P<Node>) -> Refusal {
    let (a, b) = (f.line(f.start(first)), f.line(f.end(last)));
    let lines = if a == b { format!("line {a}") } else { format!("lines {a} to {b}") };
    format!("the range cuts through a statement or an expression; the whole statement is {lines}")
}

/// A name in the code that means something declared somewhere.
pub struct Use {
    pub node: P<Node>,
    pub symbol: P<Symbol>,
    pub write: bool,
    /// In a function inside the code, which may run later.
    pub nested: bool,
}

#[derive(Default)]
pub struct Facts {
    pub uses: Vec<Use>,
    pub this: Option<P<Node>>,
    pub super_: bool,
    pub super_call: bool,
    pub arguments: bool,
    pub new_target: bool,
    pub private_names: bool,
    pub awaits: bool,
    pub yields: bool,
    pub returns: Vec<P<Node>>,
    /// A `break` or `continue` whose target is outside.
    pub jump: Option<P<Node>>,
}

#[derive(Clone, Copy, Default)]
struct Inside {
    function: bool,
    own_this: bool,
    loop_: bool,
    switch: bool,
}

impl Facts {
    pub fn of(f: &mut File, nodes: &[P<Node>]) -> Facts {
        let mut facts = Facts::default();
        for &n in nodes {
            facts.visit(f, n, Inside::default(), &mut Vec::new());
        }
        facts
    }

    fn visit(&mut self, f: &mut File, n: P<Node>, mut inside: Inside, labels: &mut Vec<&'static str>) {
        if n.flags().intersects(NodeFlags::Reparsed) {
            return;
        }
        match n.kind() {
            Kind::Identifier => return self.name(f, n, inside),
            Kind::PrivateIdentifier => self.private_names = true,
            Kind::ThisKeyword | Kind::ThisType if !inside.own_this => self.this = self.this.or(Some(n)),
            Kind::SuperKeyword if !inside.own_this => {
                self.super_ = true;
                self.super_call |= n.parent().is_some_and(|p| p.kind() == Kind::CallExpression && p.expression() == Some(n));
            }
            Kind::MetaProperty => {
                self.new_target |= !inside.own_this && n.as_meta_property().keyword_token == Kind::NewKeyword;
                return;
            }
            Kind::AwaitExpression => self.awaits |= !inside.function,
            Kind::ForOfStatement => self.awaits |= !inside.function && n.as_for_in_or_of_statement().await_modifier.is_some(),
            Kind::VariableDeclarationList => self.awaits |= !inside.function && n.flags() & NodeFlags::BlockScoped == NodeFlags::AwaitUsing,
            Kind::YieldExpression => self.yields |= !inside.function,
            Kind::ReturnStatement if !inside.function => self.returns.push(n),
            Kind::BreakStatement | Kind::ContinueStatement => {
                let stays = match n.label() {
                    Some(l) => labels.contains(&l.text()),
                    None => inside.loop_ || inside.switch && n.kind() == Kind::BreakStatement,
                };
                if !stays {
                    self.jump = self.jump.or(Some(n));
                }
                return;
            }
            Kind::LabeledStatement => {
                labels.push(n.label().map_or("", |l| l.text()));
                self.visit(f, n.statement(), inside, labels);
                labels.pop();
                return;
            }
            Kind::SwitchStatement => inside.switch = true,
            Kind::FunctionDeclaration | Kind::ClassDeclaration if n.name().is_some() => {
                let name = n.name().expect("just seen");
                self.visit(f, name, inside, labels);
                inside = Inside { function: true, own_this: true, loop_: false, switch: false };
                for c in n.iter_children().into_iter().filter(|c| *c != name) {
                    self.visit(f, c, inside, labels);
                }
                return;
            }
            Kind::PropertyAccessExpression => {
                let member = n.name().and_then(|m| f.checker.get_symbol_at_location_exported(m));
                let hidden = ModifierFlags::Private | ModifierFlags::Protected;
                self.private_names |= member.is_some_and(|m| tsrs_checker::get_declaration_modifier_flags_from_symbol_exported(m).intersects(hidden));
            }
            k if ast::is_function_like_kind(k) || k == Kind::ClassStaticBlockDeclaration => {
                inside = Inside { function: true, own_this: inside.own_this || k != Kind::ArrowFunction, loop_: false, switch: false };
            }
            _ if ast::is_class_like(n) => inside = Inside { function: true, own_this: true, loop_: false, switch: false },
            _ if ast::is_iteration_statement(n, false) => inside.loop_ = true,
            _ => {}
        }
        for c in n.iter_children() {
            self.visit(f, c, inside, labels);
        }
    }

    fn name(&mut self, f: &mut File, n: P<Node>, inside: Inside) {
        let Some(p) = n.parent() else { return };
        let is_member = match p.kind() {
            Kind::PropertyAccessExpression | Kind::PropertyAssignment | Kind::JsxAttribute => p.name() == Some(n),
            Kind::QualifiedName => p.as_qualified_name().right == n,
            Kind::BindingElement => p.property_name() == Some(n),
            Kind::ImportType => true,
            _ => false,
        };
        if is_member {
            return;
        }
        let symbol = match p.kind() {
            Kind::ShorthandPropertyAssignment if p.name() == Some(n) => f.checker.get_shorthand_assignment_value_symbol(Some(p)),
            _ => f.checker.get_symbol_at_location_exported(n),
        };
        let Some(symbol) = symbol else { return };
        if f.checker.is_arguments_symbol(symbol) {
            self.arguments |= !inside.own_this;
            return;
        }
        let kinds = SymbolFlags::ModuleMember | SymbolFlags::TypeParameter;
        if !symbol.flags().intersects(kinds) || f.checker.is_undefined_symbol(symbol) {
            return;
        }
        let write = ast::is_write_access(n);
        self.uses.push(Use { node: n, symbol, write, nested: inside.function });
    }

    /// The first use of each thing that is declared outside the selection.
    pub fn outer(&self, f: &File, s: &Selection) -> Vec<&Use> {
        let mut out: Vec<&Use> = Vec::new();
        for u in &self.uses {
            if !out.iter().any(|o| same(o.symbol, u.symbol)) && !declared_in(f, u.symbol, s) {
                out.push(u);
            }
        }
        out
    }

    pub fn of_symbol(&self, symbol: P<Symbol>) -> impl Iterator<Item = &Use> {
        self.uses.iter().filter(move |u| same(u.symbol, symbol))
    }
}

/// An exported name has two symbols with the same declarations.
pub fn same(a: P<Symbol>, b: P<Symbol>) -> bool {
    a == b || a.declarations().first().is_some_and(|d| b.declarations().first() == Some(d))
}

/// Declarations of a symbol in this file.
pub fn declarations(f: &File, s: P<Symbol>) -> impl Iterator<Item = P<Node>> + use<> {
    let file = f.file;
    s.declarations().iter().copied().filter(move |&d| ast::get_source_file_of_node(d) == Some(file))
}

pub fn declared_in(f: &File, symbol: P<Symbol>, s: &Selection) -> bool {
    declarations(f, symbol).any(|d| s.has(d))
}

/// Whether this is where the symbol gets its name.
pub fn names(n: P<Node>, symbol: P<Symbol>) -> bool {
    symbol.declarations().iter().any(|d| d.name() == Some(n))
}

/// Whether code can run again while something declared at `d` lives on.
pub fn runs_again(n: P<Node>, d: P<Node>) -> bool {
    ast::find_ancestor(n, |n| ast::is_iteration_statement(n, false) || ast::is_function_like(n))
        .is_some_and(|l| !l.contains(Some(d)) || l.kind() == Kind::ForStatement && l.initializer().is_some_and(|i| i.contains(Some(d))))
}

/// Whether a name still means the same when it is used somewhere else.
pub fn visible(f: &mut File, symbol: P<Symbol>, name: &str, at: P<Node>) -> bool {
    let meaning = SymbolFlags::Value | SymbolFlags::Type | SymbolFlags::Namespace | SymbolFlags::Alias;
    f.checker.resolve_name_exported(name, at, meaning, false).is_some_and(|s| same(s, symbol))
}

/// Whether nothing after this statement can run next.
pub fn exits(n: P<Node>) -> bool {
    match n.kind() {
        Kind::ReturnStatement | Kind::ThrowStatement => true,
        Kind::Block => n.statements().iter().any(|&s| exits(s)),
        Kind::IfStatement => {
            let i = n.as_if_statement();
            exits(i.then_statement) && i.else_statement.is_some_and(exits)
        }
        Kind::TryStatement => {
            let t = n.as_try_statement();
            t.finally_block.is_some_and(exits) || exits(t.try_block) && t.catch_clause.is_none_or(|c| exits(c.as_catch_clause().block))
        }
        _ => false,
    }
}

/// Whether the function ends after this statement.
pub fn is_last_in_function(mut n: P<Node>) -> bool {
    while let Some(p) = n.parent() {
        match p.kind() {
            Kind::Block if p.statements().last() != Some(&n) => return false,
            Kind::Block if ast::is_function_block(p) => return true,
            Kind::Block | Kind::IfStatement => n = p,
            _ => return false,
        }
    }
    false
}

/// Whether evaluating this once, earlier, later or never makes no difference.
pub fn is_pure(n: P<Node>) -> bool {
    match n.kind() {
        Kind::Identifier
        | Kind::StringLiteral
        | Kind::NumericLiteral
        | Kind::BigIntLiteral
        | Kind::NoSubstitutionTemplateLiteral
        | Kind::RegularExpressionLiteral
        | Kind::TrueKeyword
        | Kind::FalseKeyword
        | Kind::NullKeyword
        | Kind::ArrowFunction
        | Kind::FunctionExpression
        | Kind::OmittedExpression => true,
        Kind::ParenthesizedExpression
        | Kind::AsExpression
        | Kind::SatisfiesExpression
        | Kind::NonNullExpression
        | Kind::TypeOfExpression
        | Kind::VoidExpression => n.expression().is_some_and(is_pure),
        Kind::PrefixUnaryExpression => {
            let u = n.as_prefix_unary_expression();
            !matches!(u.operator, Kind::PlusPlusToken | Kind::MinusMinusToken) && is_pure(u.operand)
        }
        Kind::BinaryExpression => {
            let b = n.as_binary_expression();
            !ast::is_assignment_expression(n, false)
                && !matches!(b.operator_token.kind(), Kind::InKeyword | Kind::InstanceOfKeyword)
                && is_pure(b.left)
                && is_pure(b.right.get())
        }
        Kind::ConditionalExpression => {
            let c = n.as_conditional_expression();
            is_pure(c.condition) && is_pure(c.when_true) && is_pure(c.when_false)
        }
        Kind::TemplateExpression => n.as_template_expression().template_spans.nodes().iter().all(|s| s.expression().is_some_and(is_pure)),
        Kind::ArrayLiteralExpression => n.elements().iter().all(|&e| is_pure(e)),
        Kind::ObjectLiteralExpression => n.properties().iter().all(|p| match p.kind() {
            Kind::PropertyAssignment => p.name().is_some_and(|k| k.kind() != Kind::ComputedPropertyName) && p.initializer().is_some_and(is_pure),
            Kind::ShorthandPropertyAssignment | Kind::MethodDeclaration => true,
            _ => false,
        }),
        _ => false,
    }
}

/// Whether two evaluations can't be told apart: no object is made.
pub fn is_plain(n: P<Node>) -> bool {
    let mut plain = is_pure(n);
    walk(n, &mut |n| {
        plain &= !matches!(
            n.kind(),
            Kind::ArrowFunction | Kind::FunctionExpression | Kind::ArrayLiteralExpression | Kind::ObjectLiteralExpression | Kind::RegularExpressionLiteral
        );
        plain
    });
    plain
}

/// Whether an expression of this strength needs parentheses in the place of `n`.
pub fn needs_parentheses(n: P<Node>, strength: ast::OperatorPrecedence) -> bool {
    use ast::OperatorPrecedence as Strength;
    let Some(p) = n.parent() else { return false };
    match p.kind() {
        Kind::PropertyAccessExpression | Kind::ElementAccessExpression | Kind::CallExpression | Kind::NewExpression | Kind::NonNullExpression | Kind::TaggedTemplateExpression => {
            // Arguments and indexes are apart; what comes before them is not.
            let head = if p.kind() == Kind::TaggedTemplateExpression { p.as_tagged_template_expression().tag == n } else { p.expression() == Some(n) };
            let head_of_new = head && p.kind() == Kind::NewExpression;
            head && (strength < Strength::Member || head_of_new && strength < Strength::Primary) || !head && strength <= Strength::Comma
        }
        Kind::ExpressionWithTypeArguments => strength < Strength::Member,
        Kind::ParenthesizedExpression | Kind::ExpressionStatement | Kind::TemplateSpan | Kind::JsxExpression | Kind::ReturnStatement => false,
        Kind::BinaryExpression => {
            let b = p.as_binary_expression();
            let around = ast::get_expression_precedence(p);
            // `a - (b - c)`, `(a ** b) ** c`, and `??` next to `||`.
            strength < around
                || strength == around && (b.right.get() == n || b.operator_token.kind() == Kind::AsteriskAsteriskToken) && !ast::is_assignment_expression(p, false)
                || b.operator_token.kind() == Kind::QuestionQuestionToken && strength < Strength::BitwiseOR
                || matches!(b.operator_token.kind(), Kind::BarBarToken | Kind::AmpersandAmpersandToken) && strength <= Strength::LogicalAND && strength != around
        }
        Kind::ConditionalExpression => strength <= if p.as_conditional_expression().condition == n { Strength::Conditional } else { Strength::Comma },
        _ if ast::is_expression(p) && !matches!(p.kind(), Kind::ArrayLiteralExpression | Kind::ArrowFunction | Kind::SpreadElement) => strength < ast::get_expression_precedence(p),
        _ => strength <= Strength::Comma,
    }
}
