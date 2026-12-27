//! semadex: statements as Kotlin.

use hir::{Constant, PrimitiveType, Ty};
use syntax::{
    ast::{self, AstNode},
    NodeOrToken, SyntaxKind, SyntaxNode,
};

use super::{
    expressions::{common_number, Taker},
    facts::{bare, can_complete, is_null},
    library, Code, Converter, Jump, Level, Target,
};

/// Whether an `else` needs no `{`.
fn is_loop(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::WHILE_STMT
            | SyntaxKind::DO_WHILE_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::FOREACH_STMT
    )
}

/// The parts of a `switch` that run one after the other.
struct Branch {
    labels: Vec<ast::SwitchLabel>,
    statements: Vec<ast::Stmt>,
    node: SyntaxNode,
}

impl Converter<'_> {
    /// The statements of a block, with its comments.
    pub(super) fn block_inside(&mut self, block: &ast::Block) {
        self.scopes.push(Default::default());
        self.statements_of(block.syntax());
        self.scopes.pop();
    }

    fn statements_of(&mut self, block: &SyntaxNode) {
        let mut is_first = true;
        for element in block.children_with_tokens() {
            let after_empty_line = self.is_after_empty_line(&element) && !is_first;
            match element {
                NodeOrToken::Token(token) if token.kind().is_comment() => {
                    if after_empty_line {
                        self.line("");
                    }
                    self.own_comment(&token);
                    is_first = false;
                }
                NodeOrToken::Token(_) => {}
                NodeOrToken::Node(node) => {
                    if let Some(statement) = ast::Stmt::cast(node) {
                        if after_empty_line {
                            self.line("");
                        }
                        self.statement(&statement);
                        is_first = false;
                    }
                }
            }
        }
    }

    /// A comment between statements or members: on a line of its own, or behind the last one.
    pub(super) fn own_comment(&mut self, token: &syntax::SyntaxToken) {
        let same_line = token.prev_sibling_or_token().is_some_and(|it| {
            it.kind() != SyntaxKind::L_CURLY
                && !(it.kind() == SyntaxKind::WHITESPACE
                    && it.as_token().is_some_and(|it| it.text().contains('\n')))
        });
        let text = self.comment(token);
        if same_line && self.out.ends_with('\n') && !self.out.trim_end_matches(' ').ends_with("{\n")
        {
            self.out.pop();
            self.out.push_str(&format!(" {text}\n"));
        } else {
            self.line(&text);
        }
    }

    pub(super) fn block(&mut self, block: Option<ast::Block>) -> String {
        match block {
            Some(block) => self.braces(|this| this.block_inside(&block)),
            None => "{}".to_owned(),
        }
    }

    /// A statement where Java allows any: with `{` around it.
    fn body(&mut self, statement: Option<ast::Stmt>) -> String {
        match statement {
            Some(ast::Stmt::Block(block)) => self.block(Some(block)),
            Some(statement) => self.braces(|this| {
                this.scopes.push(Default::default());
                this.statement(&statement);
                this.scopes.pop();
            }),
            None => "{}".to_owned(),
        }
    }

    pub(super) fn statement(&mut self, statement: &ast::Stmt) {
        self.before.push(Vec::new());
        let text = self.aside(|this| this.write_statement(statement));
        let before = self.before.pop().unwrap_or_default();
        for comment in self.left_comments(statement.syntax()) {
            self.line(&comment);
        }
        for line in before {
            self.line(&line);
        }
        self.out.push_str(&text);
    }

    fn write_statement(&mut self, statement: &ast::Stmt) {
        match statement {
            ast::Stmt::Block(block) => {
                let body = self.block(Some(block.clone()));
                self.line(&format!("run {body}"));
            }
            ast::Stmt::LocalVarDecl(it) => self.local_variables(it),
            ast::Stmt::ExprStmt(it) => {
                if let Some(value) = it.expr() {
                    let text = self.expression_statement(&value);
                    self.line(&text);
                }
            }
            ast::Stmt::IfStmt(it) => {
                let text = self.if_statement(it);
                self.line(&text);
            }
            ast::Stmt::WhileStmt(it) => {
                self.enter(it.syntax(), Vec::new(), false);
                // What the condition needs in front of it would run once only.
                self.before.push(Vec::new());
                let condition = self.condition(it.condition()).text;
                let needs = self.before.pop().unwrap_or_default();
                if needs.iter().any(|it| !it.starts_with("var ")) {
                    self.fail(
                        it.syntax(),
                        "the condition of this loop needs a name for a value",
                    );
                }
                for line in needs {
                    self.line(&line);
                }
                let body = self.body(it.body());
                let label = self.leave();
                self.line(&format!("{label}while ({condition}) {body}"));
            }
            ast::Stmt::DoWhileStmt(it) => {
                self.enter(it.syntax(), Vec::new(), false);
                let body = self.body(it.body());
                let condition = self.condition(it.condition()).text;
                let label = self.leave();
                self.line(&format!("{label}do {body} while ({condition})"));
            }
            ast::Stmt::ForStmt(it) => self.for_statement(it),
            ast::Stmt::ForeachStmt(it) => self.foreach(it),
            ast::Stmt::ReturnStmt(it) => {
                let text = self.return_statement(it);
                if !text.is_empty() {
                    self.line(&text);
                }
            }
            ast::Stmt::BreakStmt(it) => {
                let label = it.label().map(|it| it.text().to_string());
                let text = self.jump(it.syntax(), label.as_deref(), true);
                self.line(&text);
            }
            ast::Stmt::ContinueStmt(it) => {
                let label = it.label().map(|it| it.text().to_string());
                let text = self.jump(it.syntax(), label.as_deref(), false);
                self.line(&text);
            }
            ast::Stmt::ThrowStmt(it) => {
                let value = it.expr().map(|it| self.value(&it).text).unwrap_or_default();
                self.line(&format!("throw {value}"));
            }
            ast::Stmt::YieldStmt(it) => {
                self.fail(it.syntax(), "this `yield` isn't at the end of its branch");
            }
            ast::Stmt::AssertStmt(it) => {
                let condition = self.condition(it.condition()).text;
                let message = it.message().map(|it| self.expr(&it).text);
                match message {
                    Some(message) => self.line(&format!("assert({condition}) {{ {message} }}")),
                    None => self.line(&format!("assert({condition})")),
                }
            }
            ast::Stmt::SynchronizedStmt(it) => {
                let lock = it.lock().map(|it| self.value(&it).text).unwrap_or_default();
                let body = self.block(it.body());
                self.line(&format!("synchronized({lock}) {body}"));
            }
            ast::Stmt::TryStmt(it) => self.try_statement(it),
            ast::Stmt::SwitchStmt(it) => self.switch_statement(it),
            ast::Stmt::LabeledStmt(it) => self.labelled(it),
            ast::Stmt::EmptyStmt(_) => {}
            ast::Stmt::ClassDecl(it) => {
                self.type_declaration(&ast::TypeDecl::ClassDecl(it.clone()));
            }
            ast::Stmt::RecordDecl(it) => {
                self.type_declaration(&ast::TypeDecl::RecordDecl(it.clone()));
            }
            ast::Stmt::InterfaceDecl(it) => {
                self.fail(it.syntax(), "Kotlin has no interfaces in functions");
            }
            ast::Stmt::EnumDecl(it) => {
                self.fail(it.syntax(), "Kotlin has no enums in functions");
            }
        }
    }

    pub(super) fn expression_statement(&mut self, value: &ast::Expr) -> String {
        match bare(value) {
            ast::Expr::AssignExpr(it) => self.assignment(&it),
            ast::Expr::UnaryExpr(it)
                if it.op_token().is_some_and(|it| {
                    matches!(it.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
                }) =>
            {
                let operator = it
                    .op_token()
                    .map(|it| it.text().to_owned())
                    .unwrap_or_default();
                let code = self.expr(value);
                match (code.level, code.text.strip_prefix(operator.as_str())) {
                    (Level::Prefix, Some(rest)) => format!("{rest}{operator}"),
                    _ => code.text,
                }
            }
            _ => self.expr(value).text,
        }
    }

    fn local_variables(&mut self, declaration: &ast::LocalVarDecl) {
        let Some(ty) = declaration.ty() else { return };
        let is_inferred = ty.syntax().text() == "var";
        for declarator in declaration.declarators() {
            let Some(name) = declarator.name() else {
                continue;
            };
            let place = name.syntax().text_range();
            let writes = self.facts.writes.get(&place).map_or(0, Vec::len);
            let mut declared = self.facts.sema.resolve_type(self.file, &ty);
            for _ in 0..declarator.extra_dims() {
                declared = Ty::array(declared);
            }
            let nullable = self.facts.is_nullable(place);
            let Some(value) = declarator.initializer() else {
                let ty = self.type_for(&ty, place, declarator.extra_dims());
                let own = self.declare_name(&name);
                if self.is_set_in_a_lambda(&name) {
                    let default = self.default_value(&declared, nullable);
                    match default {
                        Some(default) => self.line(&format!("var {own}: {ty} = {default}")),
                        None if matches!(declared, Ty::Class(..) | Ty::Array(_)) => {
                            self.line(&format!("lateinit var {own}: {ty}"));
                        }
                        None => {
                            self.fail(name.syntax(), "a lambda gives this variable its value");
                        }
                    }
                    continue;
                }
                let again = writes > 1 || nullable || self.is_set_in_a_loop(&name);
                let keyword = if again { "var" } else { "val" };
                self.line(&format!("{keyword} {own}: {ty}"));
                continue;
            };
            let taken = if is_inferred {
                self.type_of(&value)
            } else {
                declared.clone()
            };
            let taker = Taker::new(taken, nullable);
            let code = self.given(&value, &taker).text;
            let keyword = if writes == 0 { "val" } else { "var" };
            let is_said = is_inferred && !(nullable && writes > 0)
                || self.says_its_type(&value, &declared) && !nullable
                || code.starts_with("arrayOfNulls<") && !code.ends_with('>')
                || !nullable && is_function(&value);
            let own = if is_said {
                String::new()
            } else if is_inferred {
                let shape = super::types::Shape {
                    nullable: true,
                    ..Default::default()
                };
                format!(": {}", self.kotlin_type(&taker.ty, shape, None))
            } else {
                format!(": {}", self.type_for(&ty, place, declarator.extra_dims()))
            };
            let name = self.declare_name(&name);
            self.line(&format!("{keyword} {name}{own} = {code}"));
        }
    }

    /// Whether Kotlin finds the type of a declaration from its value.
    pub(super) fn says_its_type(&self, value: &ast::Expr, declared: &Ty) -> bool {
        let actual = self.type_of(value);
        if actual != *declared || actual.contains_unknown() {
            return false;
        }
        match bare(value) {
            ast::Expr::NewExpr(it) => {
                let is_diamond = it
                    .ty()
                    .and_then(|it| it.syntax().children().find_map(ast::TypeArgList::cast))
                    .is_some_and(|it| it.args().next().is_none());
                let is_raw = matches!(declared, Ty::Class(class, args) if args.is_empty()
                    && hir::class_data(self.db, *class).is_some_and(|it| !it.type_params.is_empty()));
                !is_diamond && !is_raw && it.body().is_none()
            }
            ast::Expr::CastExpr(_) | ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_) => true,
            ast::Expr::ArrayInitializer(_) | ast::Expr::ArrayCreationExpr(_) => true,
            // The result of a generic method can need the type to be found.
            ast::Expr::MethodCall(it) => {
                let method = self.facts.called(it.syntax());
                method.is_some_and(|it| hir::method_sig(self.db, it).n_type_params == 0)
            }
            _ => {
                matches!(declared, Ty::Primitive(_)) || self.is_class(declared, "java/lang/String")
            }
        }
    }

    fn default_value(&self, ty: &Ty, nullable: bool) -> Option<&'static str> {
        match ty {
            Ty::Primitive(it) => Some(zero(*it)),
            _ if nullable => Some("null"),
            _ => None,
        }
    }

    /// `try (…)` and `synchronized` become calls with a lambda, where Kotlin doesn't see that a
    /// variable gets its value once.
    fn is_set_in_a_lambda(&self, name: &ast::Name) -> bool {
        let place = name.syntax().text_range();
        self.facts
            .writes
            .get(&place)
            .into_iter()
            .flatten()
            .any(|write| {
                write
                    .ancestors()
                    .take_while(|it| !it.text_range().contains_range(place))
                    .any(|it| {
                        it.kind() == SyntaxKind::SYNCHRONIZED_STMT
                            || it
                                .children()
                                .any(|it| it.kind() == SyntaxKind::RESOURCE_LIST)
                            || it.kind() == SyntaxKind::ASSIGN_EXPR
                                && it
                                    .parent()
                                    .is_some_and(|it| it.kind() != SyntaxKind::EXPR_STMT)
                    })
            })
    }

    /// `int c; while (more()) { c = next(); }`
    fn is_set_in_a_loop(&self, name: &ast::Name) -> bool {
        let place = name.syntax().text_range();
        let writes = self.facts.writes.get(&place);
        let block = name
            .syntax()
            .ancestors()
            .find(|it| matches!(it.kind(), SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE));
        writes.into_iter().flatten().any(|write| {
            write
                .ancestors()
                .take_while(|it| Some(it) != block.as_ref())
                .any(|it| super::facts::is_loop(it.kind()))
        })
    }

    fn if_statement(&mut self, statement: &ast::IfStmt) -> String {
        let condition = self.condition(statement.condition()).text;
        let other = statement.else_branch();
        let then = statement.then_branch();
        let is_short = other.is_none()
            && matches!(
                then,
                Some(
                    ast::Stmt::ReturnStmt(_)
                        | ast::Stmt::BreakStmt(_)
                        | ast::Stmt::ContinueStmt(_)
                        | ast::Stmt::ThrowStmt(_)
                )
            );
        let body = self.body(then);
        if is_short && body.matches('\n').count() == 2 && !body.contains("//") {
            let inner = body.trim_start_matches('{').trim_end_matches('}').trim();
            if inner.len() < 60 && !inner.starts_with("/*") {
                return format!("if ({condition}) {inner}");
            }
        }
        let head = format!("if ({condition}) {body}");
        match other {
            None => head,
            Some(ast::Stmt::IfStmt(inner)) => {
                self.before.push(Vec::new());
                let text = self.if_statement(&inner);
                let before = self.before.pop().unwrap_or_default();
                if before.is_empty() {
                    return format!("{head} else {text}");
                }
                let text = self.braces(|this| {
                    for line in before {
                        this.line(&line);
                    }
                    this.line(&reindented(&text));
                });
                format!("{head} else {text}")
            }
            Some(other) => {
                let other = self.body(Some(other));
                format!("{head} else {other}")
            }
        }
    }

    // Loops and jumps.

    fn enter(&mut self, node: &SyntaxNode, update: Vec<String>, is_switch: bool) {
        let label = node
            .parent()
            .and_then(ast::LabeledStmt::cast)
            .and_then(|it| it.label())
            .map(|it| it.text().to_string());
        self.jumps.push(Jump {
            label,
            labelled: false,
            update,
            is_switch,
        });
    }

    /// Ends a loop; what comes before it is the label that something in it needs.
    fn leave(&mut self) -> String {
        match self.jumps.pop() {
            Some(jump) if jump.labelled => {
                format!("{}@ ", jump.label.as_deref().unwrap_or("loop"))
            }
            _ => String::new(),
        }
    }

    fn jump(&mut self, node: &SyntaxNode, label: Option<&str>, is_break: bool) -> String {
        let found = self.jumps.iter().rposition(|it| match label {
            Some(label) => it.label.as_deref() == Some(label),
            None => is_break || !it.is_switch,
        });
        let Some(found) = found else {
            if let (Some(label), true) = (label, is_break) {
                return format!("return@{}", library::escaped(label));
            }
            return self.fail(node, "there is no loop to leave").text;
        };
        if !is_break {
            let update = self.jumps[found].update.clone();
            for line in update {
                self.line(&line);
            }
        }
        // `do { when … } while (false)` stands for a `switch`; a loop in between hides the outer one.
        let is_innermost = self.jumps[found + 1..].is_empty();
        let word = if is_break { "break" } else { "continue" };
        if is_innermost {
            return word.to_owned();
        }
        self.jumps[found].labelled = true;
        let label = self.jumps[found].label.clone();
        if label.is_none() {
            // Two loops without a name around one another must not share one.
            let taken = self.jumps.iter().filter(|it| it.labelled).count();
            let name = if taken > 1 {
                format!("loop{taken}")
            } else {
                "loop".to_owned()
            };
            self.jumps[found].label = Some(name);
        }
        let label = self.jumps[found].label.clone().unwrap_or_default();
        format!("{word}@{label}")
    }

    fn labelled(&mut self, statement: &ast::LabeledStmt) {
        let Some(body) = statement.body() else { return };
        if is_loop(body.syntax()) {
            self.write_statement(&body);
            return;
        }
        let label = statement.label().map(|it| it.text().to_string());
        let label = library::escaped(&label.unwrap_or_default());
        let body = self.body(Some(body));
        self.line(&format!("run {label}@{body}"));
    }

    fn foreach(&mut self, statement: &ast::ForeachStmt) {
        let (Some(param), Some(iterable)) = (statement.param(), statement.iterable()) else {
            return;
        };
        let Some(name) = param.name() else { return };
        let iterable = self.value(&iterable).text;
        self.enter(statement.syntax(), Vec::new(), false);
        self.scopes.push(Default::default());
        let own = self.declare_name(&name);
        let place = name.syntax().text_range();
        let is_written = self.facts.is_written(place);
        let declared = param
            .ty()
            .map(|it| self.facts.sema.resolve_type(self.file, &it));
        let element = self.element_of(&statement.iterable());
        // `for (long it : ints)` counts further, `for (int it : list)` can't.
        let widened = match (declared.as_ref(), element.as_ref()) {
            (Some(to), Some(from)) => match (self.unboxed(from), to) {
                (Some(from), Ty::Primitive(to)) if from != *to => Some(*to),
                _ => None,
            },
            _ => None,
        };
        let body = self.braces(|this| {
            if is_written || widened.is_some() {
                let end = widened
                    .map(|it| format!(".to{}()", super::types::primitive(it)))
                    .unwrap_or_default();
                let keyword = if is_written { "var" } else { "val" };
                this.line(&format!("{keyword} {own} = {own}{end}"));
            }
            match statement.body() {
                Some(ast::Stmt::Block(block)) => this.block_inside(&block),
                Some(other) => this.statement(&other),
                None => {}
            }
        });
        self.scopes.pop();
        let label = self.leave();
        self.line(&format!("{label}for ({own} in {iterable}) {body}"));
    }

    fn element_of(&self, iterable: &Option<ast::Expr>) -> Option<Ty> {
        let ty = self.type_of(iterable.as_ref()?);
        if let Ty::Array(element) = &ty {
            return Some((**element).clone());
        }
        let class = hir::lookup_class(self.db, self.facts.platform, "java/lang/Iterable")?;
        let found = hir::find_super(self.db, self.facts.platform, &ty, class)?;
        match found {
            Ty::Class(_, args) => args.first().map(|it| self.without_wildcard(it)),
            _ => None,
        }
    }

    fn for_statement(&mut self, statement: &ast::ForStmt) {
        self.scopes.push(Default::default());
        if let Some(range) = self.counted_range(statement) {
            self.enter(statement.syntax(), Vec::new(), false);
            let (name, range) = range;
            let own = self.declare_name(&name);
            let body = self.body(statement.body());
            let label = self.leave();
            self.scopes.pop();
            self.line(&format!("{label}for ({own} in {range}) {body}"));
            return;
        }
        self.scopes.pop();
        if let Some(init) = statement.init() {
            if let Some(declaration) = init.local_var_decl() {
                self.local_variables(&declaration);
            }
            for value in init.exprs() {
                let text = self.expression_statement(&value);
                self.line(&text);
            }
        }
        let update: Vec<ast::Expr> = statement
            .update()
            .into_iter()
            .flat_map(|it| it.exprs())
            .collect();
        let update: Vec<String> = update
            .iter()
            .map(|it| self.expression_statement(it))
            .collect();
        self.enter(statement.syntax(), update.clone(), false);
        let condition = self.condition(statement.condition()).text;
        let falls_out = statement.body().is_none_or(|it| can_complete(&it));
        let body = self.braces(|this| {
            match statement.body() {
                Some(ast::Stmt::Block(block)) => this.block_inside(&block),
                Some(other) => this.statement(&other),
                None => {}
            }
            if falls_out {
                for line in &update {
                    this.line(line);
                }
            }
        });
        let label = self.leave();
        self.line(&format!("{label}while ({condition}) {body}"));
    }

    /// `for (int i = 0; i < n; i++)` as `i in 0 until n`, if `n` stays the same.
    fn counted_range(&mut self, statement: &ast::ForStmt) -> Option<(ast::Name, String)> {
        let declaration = statement.init()?.local_var_decl()?;
        let mut declarators = declaration.declarators();
        let (declarator, None) = (declarators.next()?, declarators.next()) else {
            return None;
        };
        let name = declarator.name()?;
        let place = name.syntax().text_range();
        let start = declarator.initializer()?;
        let ty = self.facts.sema.resolve_type(self.file, &declaration.ty()?);
        if ty != Ty::INT || self.unboxed(&self.type_of(&start)) != Some(PrimitiveType::Int) {
            return None;
        }
        let ast::Expr::BinaryExpr(condition) = bare(&statement.condition()?) else {
            return None;
        };
        if self.facts.place_of(&condition.lhs()?) != Some(place)
            || self.facts.writes.get(&place).map_or(0, Vec::len) != 1
        {
            return None;
        }
        let end = condition.rhs()?;
        if self.unboxed(&self.type_of(&end)) != Some(PrimitiveType::Int)
            || !self.stays_the_same(&end, statement.syntax())
        {
            return None;
        }
        let mut updates = statement.update()?.exprs();
        let (update, None) = (updates.next()?, updates.next()) else {
            return None;
        };
        let (up, step) = match bare(&update) {
            ast::Expr::PostfixExpr(it) => (it.op_token()?.kind() == SyntaxKind::PLUS_PLUS, None),
            ast::Expr::UnaryExpr(it) => (it.op_token()?.kind() == SyntaxKind::PLUS_PLUS, None),
            ast::Expr::AssignExpr(it) => {
                let up = match it.op_token()?.kind() {
                    SyntaxKind::PLUS_EQ => true,
                    SyntaxKind::MINUS_EQ => false,
                    _ => return None,
                };
                let step = it.rhs()?;
                let ast::Expr::Literal(literal) = bare(&step) else {
                    return None;
                };
                let text = literal.syntax().text().to_string();
                (up, Some(text).filter(|it| it != "1" && it != "0"))
            }
            _ => return None,
        };
        let taker = Taker::new(Ty::INT, false);
        let first = self.given(&start, &taker).at(Level::Sum);
        let last = self.given(&end, &taker);
        let range = match (condition.op_kind()?, up) {
            (SyntaxKind::LT, true) => format!("{first} until {}", last.at(Level::Sum)),
            (SyntaxKind::LT_EQ, true) => format!("{first}..{}", last.at(Level::Sum)),
            (SyntaxKind::GT_EQ, false) => format!("{first} downTo {}", last.at(Level::Sum)),
            (SyntaxKind::GT, false) => format!("{first} downTo {} + 1", last.at(Level::Sum)),
            _ => return None,
        };
        let step = step.map(|it| format!(" step {it}")).unwrap_or_default();
        Some((name, format!("{range}{step}")))
    }

    /// Whether an expression has one value for as long as a loop runs.
    fn stays_the_same(&self, expr: &ast::Expr, during: &SyntaxNode) -> bool {
        match bare(expr) {
            ast::Expr::Literal(_) => true,
            ast::Expr::NameExpr(_) => {
                let Some(place) = self.facts.place_of(expr) else {
                    return self.constant_of(expr).is_some();
                };
                let is_field = self
                    .facts
                    .declaration(place)
                    .and_then(|it| it.parent())
                    .is_some_and(|it| it.kind() == SyntaxKind::FIELD_DECL);
                if is_field {
                    return !self.facts.is_written_later(place);
                }
                self.facts.writes.get(&place).is_none_or(|writes| {
                    !writes
                        .iter()
                        .any(|it| during.text_range().contains_range(it.text_range()))
                })
            }
            ast::Expr::BinaryExpr(it) => {
                it.lhs().is_some_and(|it| self.stays_the_same(&it, during))
                    && it.rhs().is_some_and(|it| self.stays_the_same(&it, during))
            }
            ast::Expr::FieldAccess(it) => {
                let is_length = it.name_ref().is_some_and(|it| it.text() == "length");
                let receiver = it.receiver();
                is_length
                    && receiver.is_some_and(|it| {
                        matches!(self.type_of(&it), Ty::Array(_))
                            && self.stays_the_same(&it, during)
                    })
                    || self.constant_of(expr).is_some()
            }
            ast::Expr::MethodCall(it) => {
                let is_length = it.name_ref().is_some_and(|it| it.text() == "length");
                is_length
                    && it.receiver().is_some_and(|it| {
                        self.is_class(&self.type_of(&it), "java/lang/String")
                            && self.stays_the_same(&it, during)
                    })
            }
            _ => false,
        }
    }

    fn constant_of(&self, expr: &ast::Expr) -> Option<Constant> {
        let body = self.facts.sema.body_of(self.file, expr.syntax())?;
        let result = self.facts.sema.infer(body);
        hir::expr_constant(self.db, &result, expr.syntax())
    }

    // Leaving a function.

    fn return_statement(&mut self, statement: &ast::ReturnStmt) -> String {
        let target = self.targets.last().cloned();
        match target {
            Some(Target::Function { result, nullable }) => match statement.expr() {
                None => "return".to_owned(),
                Some(value) => {
                    let value = self.given(&value, &Taker::new(result, nullable)).text;
                    format!("return {value}")
                }
            },
            Some(Target::Lambda { result, .. }) => {
                let is_last = self.is_last_of_lambda(statement.syntax());
                let nullable = !matches!(result, Ty::Primitive(_));
                let value = statement
                    .expr()
                    .map(|it| self.given(&it, &Taker::new(result, nullable)).text);
                match (value, is_last) {
                    (Some(value), true) => value,
                    (None, true) => String::new(),
                    (value, false) => {
                        if let Some(Target::Lambda { labelled, .. }) = self.targets.last_mut() {
                            *labelled = true;
                        }
                        match value {
                            Some(value) => format!("return@lambda {value}"),
                            None => "return@lambda".to_owned(),
                        }
                    }
                }
            }
            Some(Target::Nowhere) | None => {
                self.fail(statement.syntax(), "there is nowhere to return to")
                    .text
            }
        }
    }

    fn is_last_of_lambda(&self, statement: &SyntaxNode) -> bool {
        let Some(block) = statement.parent() else {
            return false;
        };
        block
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::LAMBDA_EXPR)
            && block.last_child().as_ref() == Some(statement)
    }

    fn try_statement(&mut self, statement: &ast::TryStmt) {
        let resources: Vec<ast::Resource> = statement
            .resource_list()
            .into_iter()
            .flat_map(|it| it.resources())
            .collect();
        let has_more =
            statement.catch_clauses().next().is_some() || statement.finally_clause().is_some();
        if !resources.is_empty() && !has_more {
            let text = self.with_resources(&resources, statement.body());
            self.line(&text);
            return;
        }
        let body = if resources.is_empty() {
            self.block(statement.body())
        } else {
            self.braces(|this| {
                let text = this.with_resources(&resources, statement.body());
                this.line(&text);
            })
        };
        let mut text = format!("try {body}");
        for clause in statement.catch_clauses() {
            let Some(param) = clause.param() else {
                continue;
            };
            let Some(name) = param.name() else { continue };
            let types: Vec<ast::Type> = match param.ty() {
                Some(ast::Type::UnionType(it)) => it.types().collect(),
                other => other.into_iter().collect(),
            };
            for ty in types {
                let ty = self.plain_type(&ty);
                self.scopes.push(Default::default());
                let own = self.declare_name(&name);
                let is_written = self.facts.is_written(name.syntax().text_range());
                let body = self.braces(|this| {
                    if is_written {
                        this.line(&format!("var {own} = {own}"));
                    }
                    if let Some(block) = clause.body() {
                        this.block_inside(&block);
                    }
                });
                self.scopes.pop();
                text.push_str(&format!(" catch ({own}: {ty}) {body}"));
            }
        }
        if let Some(clause) = statement.finally_clause() {
            let body = self.block(clause.body());
            text.push_str(&format!(" finally {body}"));
        }
        self.line(&text);
    }

    fn with_resources(&mut self, resources: &[ast::Resource], body: Option<ast::Block>) -> String {
        let Some((first, rest)) = resources.split_first() else {
            return String::new();
        };
        self.scopes.push(Default::default());
        let (value, name) = match first.declarator() {
            Some(it) => {
                let value = it
                    .initializer()
                    .map(|it| self.expr(&it))
                    .unwrap_or(Code::whole(""));
                let name = it.name().map(|it| self.declare_name(&it));
                (value, name)
            }
            None => {
                let value = first.expr().map(|it| self.expr(&it));
                (value.unwrap_or(Code::whole("")), None)
            }
        };
        let head = match &name {
            Some(name) => format!("{name} ->"),
            None => String::new(),
        };
        let inner = self.braces(|this| {
            if rest.is_empty() {
                if let Some(block) = body {
                    this.block_inside(&block);
                }
            } else {
                let text = this.with_resources(rest, body);
                this.line(&text);
            }
        });
        self.scopes.pop();
        let inner = match (head.is_empty(), inner.strip_prefix('{')) {
            (false, Some("}")) => format!("{{ {head} }}"),
            (false, Some(rest)) => format!("{{ {head}{rest}"),
            _ => inner,
        };
        format!("{}.use {inner}", value.at(Level::Postfix))
    }

    // `switch`

    fn branches(&self, block: &ast::SwitchBlock) -> Vec<Branch> {
        let mut branches: Vec<Branch> = Vec::new();
        let mut waiting: Vec<ast::SwitchLabel> = Vec::new();
        for case in block.cases() {
            waiting.extend(case.syntax().children().filter_map(ast::SwitchLabel::cast));
            let statements: Vec<ast::Stmt> = case.statements().collect();
            if statements.is_empty() && !case.is_arrow() {
                continue;
            }
            branches.push(Branch {
                labels: std::mem::take(&mut waiting),
                statements,
                node: case.syntax().clone(),
            });
        }
        if !waiting.is_empty() {
            branches.push(Branch {
                labels: waiting,
                statements: Vec::new(),
                node: block.syntax().clone(),
            });
        }
        branches
    }

    /// The text before `->`.
    fn branch_head(&mut self, branch: &Branch, subject: &Subject) -> String {
        let mut parts = Vec::new();
        for label in &branch.labels {
            if label.is_default() {
                return "else".to_owned();
            }
            for value in label.exprs() {
                parts.push(self.case_value(&value, &subject.ty));
            }
            let patterns: Vec<ast::Pattern> = label.patterns().collect();
            for pattern in &patterns {
                let test = self.matches(pattern, &subject.text);
                let guard = label.guard().and_then(|it| it.expr());
                let guard = guard.map(|it| self.condition(Some(it)));
                parts.push(match guard {
                    Some(guard) => {
                        format!("{} && {}", test.at(Level::And), guard.at(Level::Equality))
                    }
                    None => test.text,
                });
            }
        }
        if subject.is_by_type {
            let test = format!("{} is ", subject.text);
            let tests = parts.iter().map(|it| match it.strip_prefix(&test) {
                Some(class) => format!("is {class}"),
                None => it.clone(),
            });
            return tests.collect::<Vec<_>>().join(", ");
        }
        if subject.is_tested && !parts.is_empty() {
            let tests: Vec<String> = parts
                .iter()
                .map(|it| {
                    let is_test = it.contains(" is ") || it.contains(" && ");
                    if is_test {
                        it.clone()
                    } else {
                        format!("{} == {it}", subject.text)
                    }
                })
                .collect();
            return tests.join(" || ");
        }
        parts.join(", ")
    }

    fn case_value(&mut self, value: &ast::Expr, ty: &Ty) -> String {
        let class = ty.as_class().filter(|it| {
            hir::class_data(self.db, *it).is_some_and(|it| it.kind == hir::ClassKind::Enum)
        });
        if let (Some(class), ast::Expr::NameExpr(name)) = (class, bare(value)) {
            let name = name.name_ref().map(|it| library::escaped(&it.text()));
            return format!(
                "{}.{}",
                self.class_name(class, None),
                name.unwrap_or_default()
            );
        }
        let to = self.unboxed(ty).map_or(ty.clone(), Ty::Primitive);
        self.given(value, &Taker::new(to, true)).text
    }

    fn subject(&mut self, scrutinee: Option<ast::Expr>, block: &ast::SwitchBlock) -> Subject {
        let Some(value) = scrutinee else {
            return Subject::default();
        };
        let ty = self.type_of(&value);
        let is_tested = block
            .cases()
            .flat_map(|it| it.syntax().children().filter_map(ast::SwitchLabel::cast))
            .any(|it| it.patterns().next().is_some());
        let has_null = block
            .cases()
            .flat_map(|it| it.syntax().children().filter_map(ast::SwitchLabel::cast))
            .flat_map(|it| it.exprs().collect::<Vec<_>>())
            .any(|it| is_null(&it));
        if !is_tested {
            let text = if has_null {
                self.expr(&value).text
            } else {
                self.value(&value).text
            };
            return Subject {
                text,
                ty,
                ..Subject::default()
            };
        }
        // Only `case Circle it ->`, which is `is Circle ->`.
        let is_by_type = block
            .cases()
            .flat_map(|it| it.syntax().children().filter_map(ast::SwitchLabel::cast))
            .all(|it| {
                it.guard().is_none()
                    && it.patterns().all(|it| match it {
                        ast::Pattern::TypePattern(it) => {
                            it.ty().is_some_and(|it| self.array_element(&it).is_none())
                        }
                        _ => false,
                    })
            });
        let text = match self.stable(&value) {
            Some(text) => text,
            None => {
                let code = self.expr(&value).text;
                let name = self.declare("subject");
                if let Some(lines) = self.before.last_mut() {
                    lines.push(format!("val {name} = {code}"));
                }
                name
            }
        };
        Subject {
            text,
            ty,
            is_tested: !is_by_type,
            is_by_type,
        }
    }

    fn switch_statement(&mut self, statement: &ast::SwitchStmt) {
        let Some(block) = statement.block() else {
            return;
        };
        let subject = self.subject(statement.scrutinee(), &block);
        let branches = self.branches(&block);
        self.no_shared_locals(&branches);
        let is_old = block.cases().any(|it| !it.is_arrow());
        // A `break` that isn't at the end of its branch.
        let leaves_early = branches
            .iter()
            .any(|it| self.breaks_early(it, statement.syntax()));
        if leaves_early {
            self.enter(statement.syntax(), Vec::new(), true);
            self.indent += 1;
        }
        let mut has_else = false;
        let mut texts: Vec<(bool, String)> = Vec::new();
        self.indent += 1;
        for (idx, branch) in branches.iter().enumerate() {
            let head = self.branch_head(branch, &subject);
            has_else |= head == "else";
            // Without a `break` the next branches run as well.
            let mut run: Vec<ast::Stmt> = branch.statements.clone();
            let mut next = idx + 1;
            while is_old && run.iter().all(can_complete) && next < branches.len() {
                run.extend(branches[next].statements.clone());
                next += 1;
            }
            let comments: Vec<String> = branch
                .node
                .children_with_tokens()
                .filter_map(NodeOrToken::into_token)
                .filter(|it| it.kind().is_comment())
                .filter(|it| !self.comments.contains(&it.text_range()))
                .collect::<Vec<_>>()
                .iter()
                .map(|it| self.comment(it))
                .collect();
            let body = self.braces(|this| {
                this.scopes.push(Default::default());
                for comment in &comments {
                    this.line(comment);
                }
                this.run_of_branch(&run, statement.syntax());
                this.scopes.pop();
            });
            let body = if body.matches('\n').count() == 2 && !body.contains("//") {
                let inner = body.trim_start_matches('{').trim_end_matches('}').trim();
                let is_simple = !inner.contains(" = ") || inner.ends_with('}');
                let is_plain = !inner.starts_with("val ") && !inner.starts_with("var ");
                if is_simple && is_plain && !inner.starts_with("/*") {
                    inner.to_owned()
                } else {
                    body
                }
            } else {
                body
            };
            texts.push((head == "else", format!("{head} -> {body}")));
        }
        self.indent -= 1;
        // Kotlin takes the first that fits, so `default` goes last.
        texts.sort_by_key(|(is_else, _)| *is_else);
        let mut text = self.when_head(&subject);
        self.indent += 1;
        for (_, branch) in &texts {
            text.push_str(&format!("\n{}{branch}", "    ".repeat(self.indent)));
        }
        if !has_else {
            text.push_str(&format!("\n{}else -> {{}}", "    ".repeat(self.indent)));
        }
        self.indent -= 1;
        text.push_str(&format!("\n{}}}", "    ".repeat(self.indent)));
        if leaves_early {
            self.indent -= 1;
            let label = self.leave();
            let indent = "    ".repeat(self.indent);
            self.line(&format!(
                "{label}do {{\n{indent}    {text}\n{indent}}} while (false)"
            ));
        } else {
            self.line(&text);
        }
    }

    fn when_head(&self, subject: &Subject) -> String {
        if subject.is_tested {
            "when {".to_owned()
        } else {
            format!("when ({}) {{", subject.text)
        }
    }

    /// Kotlin has no variable that two branches share.
    fn no_shared_locals(&mut self, branches: &[Branch]) {
        for branch in branches {
            let declarations = branch.statements.iter().filter_map(|it| match it {
                ast::Stmt::LocalVarDecl(it) => Some(it.clone()),
                _ => None,
            });
            let names: Vec<ast::Name> = declarations
                .flat_map(|it| it.declarators().collect::<Vec<_>>())
                .filter_map(|it| it.name())
                .collect();
            for name in names {
                let uses = self.facts.uses.get(&name.syntax().text_range());
                let elsewhere = uses.is_some_and(|it| {
                    it.iter()
                        .any(|it| !branch.node.text_range().contains_range(it.text_range()))
                });
                if elsewhere {
                    self.fail(
                        name.syntax(),
                        "another branch of the `switch` uses this variable",
                    );
                }
            }
        }
    }

    fn breaks_early(&self, branch: &Branch, switch: &SyntaxNode) -> bool {
        let last = last_break(&branch.statements);
        branch.statements.iter().any(|it| {
            it.syntax().descendants().any(|node| {
                node.kind() == SyntaxKind::BREAK_STMT
                    && Some(&node) != last.as_ref()
                    && ast::BreakStmt::cast(node.clone()).is_some_and(|it| it.label().is_none())
                    && node
                        .ancestors()
                        .skip(1)
                        .find(|it| is_loop(it) || it.kind() == SyntaxKind::SWITCH_STMT)
                        .as_ref()
                        == Some(switch)
            })
        })
    }

    /// The statements of a branch without the `break` at the end.
    fn run_of_branch(&mut self, run: &[ast::Stmt], switch: &SyntaxNode) {
        let last = last_break(run);
        for statement in run {
            if Some(statement.syntax()) == last.as_ref() {
                break;
            }
            // `{ …; break; }`
            if let ast::Stmt::Block(block) = statement {
                if run.len() == 1
                    || last
                        .as_ref()
                        .is_some_and(|it| it.parent().as_ref() == Some(block.syntax()))
                {
                    for inner in block.syntax().children_with_tokens() {
                        match inner {
                            NodeOrToken::Token(it) if it.kind().is_comment() => {
                                self.own_comment(&it)
                            }
                            NodeOrToken::Node(it) if Some(&it) != last.as_ref() => {
                                if let Some(it) = ast::Stmt::cast(it) {
                                    self.statement(&it);
                                }
                            }
                            _ => {}
                        }
                    }
                    if !can_complete(statement) {
                        break;
                    }
                    continue;
                }
            }
            self.statement(statement);
            if !can_complete(statement) {
                break;
            }
        }
        _ = switch;
    }

    pub(super) fn switch_value(&mut self, expr: &ast::SwitchExpr, taker: &Taker) -> Code {
        let Some(block) = expr.block() else {
            return self.fail(expr.syntax(), "a `switch` has no branches");
        };
        let subject = self.subject(expr.scrutinee(), &block);
        let branches = self.branches(&block);
        self.no_shared_locals(&branches);
        let own = self.type_of(&ast::Expr::SwitchExpr(expr.clone()));
        let inner = match (&own, self.unboxed(&taker.ty)) {
            (Ty::Primitive(it), Some(to)) if *it != to && common_number(*it, to) == to => {
                Taker::new(Ty::Primitive(to), false)
            }
            (Ty::Primitive(_), None) => Taker::new(own.clone(), false),
            _ => taker.clone(),
        };
        let mut texts: Vec<(bool, String)> = Vec::new();
        self.indent += 1;
        let is_old = block.cases().any(|it| !it.is_arrow());
        for (idx, branch) in branches.iter().enumerate() {
            let head = self.branch_head(branch, &subject);
            let mut run: Vec<ast::Stmt> = branch.statements.clone();
            let mut next = idx + 1;
            while is_old && run.iter().all(can_complete) && next < branches.len() {
                run.extend(branches[next].statements.clone());
                next += 1;
            }
            let body = match run.as_slice() {
                [ast::Stmt::ExprStmt(it)] if !is_old => match it.expr() {
                    Some(value) => {
                        self.before.push(Vec::new());
                        let value = self.given(&value, &inner).text;
                        let before = self.before.pop().unwrap_or_default();
                        if before.is_empty() {
                            value
                        } else {
                            self.braces(|this| {
                                for line in before {
                                    this.line(&line);
                                }
                                this.line(&value);
                            })
                        }
                    }
                    None => String::new(),
                },
                [ast::Stmt::YieldStmt(it)] => match it.expr() {
                    Some(value) => self.given(&value, &inner).text,
                    None => String::new(),
                },
                _ => {
                    let statements: Vec<ast::Stmt> = match run.as_slice() {
                        [ast::Stmt::Block(block)] => block.statements().collect(),
                        _ => run.clone(),
                    };
                    self.braces(|this| {
                        this.scopes.push(Default::default());
                        for statement in &statements {
                            this.yielding(statement, &inner);
                        }
                        this.scopes.pop();
                    })
                }
            };
            texts.push((head == "else", format!("{head} -> {body}")));
        }
        self.indent -= 1;
        texts.sort_by_key(|(is_else, _)| *is_else);
        let has_else = texts.iter().any(|(is_else, _)| *is_else);
        let mut text = self.when_head(&subject);
        self.indent += 1;
        for (_, branch) in &texts {
            text.push_str(&format!("\n{}{branch}", "    ".repeat(self.indent)));
        }
        let is_complete = !subject.is_tested
            && (!subject.is_by_type
                || subject
                    .ty
                    .as_class()
                    .and_then(|it| hir::class_header(self.db, it))
                    .is_some_and(|it| it.flags.contains(hir::Modifiers::SEALED)));
        if !has_else && !is_complete {
            text.push_str(&format!(
                "\n{}else -> throw MatchException(null, null)",
                "    ".repeat(self.indent)
            ));
        }
        self.indent -= 1;
        text.push_str(&format!("\n{}}}", "    ".repeat(self.indent)));
        Code::whole(text)
    }

    /// A statement at the end of a branch that gives the value.
    fn yielding(&mut self, statement: &ast::Stmt, taker: &Taker) {
        match statement {
            ast::Stmt::YieldStmt(it) => {
                self.before.push(Vec::new());
                let value = it.expr().map(|it| self.given(&it, taker).text);
                for line in self.before.pop().unwrap_or_default() {
                    self.line(&line);
                }
                self.line(&value.unwrap_or_default());
            }
            ast::Stmt::IfStmt(it) if it.else_branch().is_some() && !can_complete(statement) => {
                let condition = self.condition(it.condition()).text;
                let mut texts = Vec::new();
                for branch in [it.then_branch(), it.else_branch()].into_iter().flatten() {
                    texts.push(self.braces(|this| match &branch {
                        ast::Stmt::Block(block) => {
                            for inner in block.statements() {
                                this.yielding(&inner, taker);
                            }
                        }
                        other => this.yielding(other, taker),
                    }));
                }
                self.line(&format!("if ({condition}) {} else {}", texts[0], texts[1]));
            }
            other => self.statement(other),
        }
    }
}

/// What a `when` looks at.
#[derive(Default)]
struct Subject {
    text: String,
    ty: Ty,
    /// The branches are conditions, as patterns have them.
    is_tested: bool,
    /// The branches are types.
    is_by_type: bool,
}

/// The `break` that ends a branch.
fn last_break(statements: &[ast::Stmt]) -> Option<SyntaxNode> {
    match statements.last()? {
        ast::Stmt::BreakStmt(it) if it.label().is_none() => Some(it.syntax().clone()),
        ast::Stmt::Block(block) => {
            let inner: Vec<ast::Stmt> = block.statements().collect();
            match inner.last()? {
                ast::Stmt::BreakStmt(it) if it.label().is_none() => Some(it.syntax().clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_function(value: &ast::Expr) -> bool {
    matches!(
        bare(value),
        ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)
    )
}

pub(super) fn zero(ty: PrimitiveType) -> &'static str {
    match ty {
        PrimitiveType::Boolean => "false",
        PrimitiveType::Char => "'\\u0000'",
        PrimitiveType::Float => "0f",
        PrimitiveType::Double => "0.0",
        _ => "0",
    }
}

/// Lines that were written one step further out than they stand now.
fn reindented(text: &str) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default().to_owned();
    lines.fold(first, |text, line| {
        if line.is_empty() {
            text + "\n"
        } else {
            format!("{text}\n    {line}")
        }
    })
}
