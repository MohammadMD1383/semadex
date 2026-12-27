//! semadex: expressions as Kotlin.

use hir::{
    Constant, Definition, MethodId, Modifiers, NullAnnotation, PrimitiveType, Ty, Visibility,
};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use super::{
    facts::{bare, is_null, Place},
    library::{self, Member},
    types::{primitive, Shape},
    Code, Converter, Level, Target,
};

/// What takes a value: its type, and whether it takes null.
#[derive(Clone)]
pub(super) struct Taker {
    pub ty: Ty,
    pub nullable: bool,
    /// It only reads the array that it gets.
    pub reads_array: bool,
    /// It takes an array with elements that are null.
    pub null_elements: bool,
}

impl Taker {
    pub fn new(ty: Ty, nullable: bool) -> Taker {
        Taker {
            ty,
            nullable,
            reads_array: false,
            null_elements: false,
        }
    }
}

/// `"` and `'` of Kotlin, for text that Java means.
pub(super) fn quoted(text: &str, quote: char) -> String {
    let mut result = String::from(quote);
    for it in text.chars() {
        match it {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\u{8}' => result.push_str("\\b"),
            '\\' => result.push_str("\\\\"),
            '$' if quote == '"' => result.push_str("\\$"),
            it if it == quote => {
                result.push('\\');
                result.push(it);
            }
            it if (it as u32) < 0x20 || it as u32 == 0x7f => {
                result.push_str(&format!("\\u{:04x}", it as u32));
            }
            it => result.push(it),
        }
    }
    result.push(quote);
    result
}

fn is_literal(expr: &ast::Expr) -> bool {
    match bare(expr) {
        ast::Expr::Literal(_) => true,
        ast::Expr::UnaryExpr(it) => {
            it.op_token()
                .is_some_and(|it| it.kind() == SyntaxKind::MINUS)
                && matches!(it.operand(), Some(ast::Expr::Literal(_)))
        }
        _ => false,
    }
}

/// Whether evaluating an expression twice does the same as once.
pub(super) fn is_pure(expr: &ast::Expr) -> bool {
    !expr.syntax().descendants().any(|it| {
        matches!(
            it.kind(),
            SyntaxKind::METHOD_CALL
                | SyntaxKind::NEW_EXPR
                | SyntaxKind::ASSIGN_EXPR
                | SyntaxKind::POSTFIX_EXPR
                | SyntaxKind::ARRAY_CREATION_EXPR
                | SyntaxKind::SWITCH_EXPR
        ) || ast::UnaryExpr::cast(it).is_some_and(|it| {
            it.op_token().is_some_and(|it| {
                matches!(it.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
            })
        })
    })
}

fn breaks_line_before(node: &SyntaxNode) -> bool {
    node.prev_sibling_or_token()
        .and_then(|it| it.into_token())
        .is_some_and(|it| it.kind() == SyntaxKind::WHITESPACE && it.text().contains('\n'))
}

fn mentions(ty: &Ty, param: &Ty) -> bool {
    if ty == param {
        return true;
    }
    match ty {
        Ty::Class(_, args) => args.iter().any(|it| mentions(it, param)),
        Ty::Array(it) => mentions(it, param),
        Ty::Wildcard(hir::Wildcard::Extends(it) | hir::Wildcard::Super(it)) => mentions(it, param),
        _ => false,
    }
}

/// What `param` in `declared` is in `actual`.
fn found_for(param: &Ty, declared: &Ty, actual: &Ty) -> Option<Ty> {
    if declared == param {
        return Some(actual.clone());
    }
    match (declared, actual) {
        (Ty::Class(one, args), Ty::Class(other, given)) if one == other => args
            .iter()
            .zip(given.iter())
            .find_map(|(one, other)| found_for(param, one, other)),
        (Ty::Array(one), Ty::Array(other)) => found_for(param, one, other),
        (
            Ty::Wildcard(hir::Wildcard::Extends(one) | hir::Wildcard::Super(one)),
            Ty::Wildcard(hir::Wildcard::Extends(other) | hir::Wildcard::Super(other)),
        ) => found_for(param, one, other),
        _ => None,
    }
}

fn is_array_of(subject: &str, element: &str) -> Code {
    Code::new(
        format!("{subject} is Array<*> && {subject}.isArrayOf<{element}>()"),
        Level::And,
    )
}

impl Converter<'_> {
    pub(super) fn type_of(&self, expr: &ast::Expr) -> Ty {
        self.facts.type_of(expr)
    }

    pub(super) fn unboxed(&self, ty: &Ty) -> Option<PrimitiveType> {
        match ty {
            Ty::Primitive(it) => Some(*it),
            Ty::Class(class, _) => PrimitiveType::from_boxed_class(&self.binary_name(*class)),
            _ => None,
        }
    }

    fn is_string(&self, ty: &Ty) -> bool {
        self.is_class(ty, "java/lang/String")
    }

    fn constant(&self, expr: &ast::Expr) -> Option<Constant> {
        let body = self.facts.sema.body_of(self.file, expr.syntax())?;
        let result = self.facts.sema.infer(body);
        hir::expr_constant(self.db, &result, expr.syntax())
    }

    /// An expression where something takes its value.
    pub(super) fn given(&mut self, expr: &ast::Expr, taker: &Taker) -> Code {
        let inner = bare(expr);
        match &inner {
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) => {
                let own = self.type_of(&inner);
                let of_taker = self.with_own_params(&taker.ty, expr.syntax());
                let is_told = matches!(&taker.ty, Ty::Class(_, args) if !args.is_empty())
                    && !of_taker.contains_unknown();
                let ty = if own.is_unknown() || is_told {
                    &taker.ty
                } else {
                    &own
                };
                return self.function_value(&inner, ty, false);
            }
            ast::Expr::ArrayInitializer(it) => return self.array_of(it, &taker.ty),
            ast::Expr::ArrayCreationExpr(it) if taker.null_elements => {
                if it.initializer().is_none() {
                    let sizes: Vec<ast::Expr> = it.dims().filter_map(|it| it.expr()).collect();
                    let ty = self.type_of(&inner);
                    return self.array_with(&ty, &sizes, true);
                }
            }
            ast::Expr::ConditionalExpr(it) => return self.conditional(it, taker),
            ast::Expr::SwitchExpr(it) => return self.switch_value(it, taker),
            _ => {}
        }
        let from = self.type_of(expr);
        let nullable = self.facts.can_be_null(expr);
        let to = self.unboxed(&taker.ty);
        let (Some(from), Some(to)) = (self.unboxed(&from), to) else {
            let mut code = self.expr(expr);
            if (nullable || is_null(expr)) && !taker.nullable && self.facts.is_unbounded(&taker.ty)
            {
                // The caller of a generic method can mean a type with null.
                let ty = self.kotlin_type(&taker.ty, Shape::default(), None);
                return Code::new(format!("{} as {ty}", code.at(Level::As)), Level::As);
            }
            let nullable =
                nullable || matches!(taker.ty, Ty::Class(..)) && self.is_null_for_kotlin(expr);
            if nullable && !taker.nullable && !is_null(expr) {
                code = code.not_null();
            }
            if !taker.reads_array && matches!(taker.ty, Ty::Array(_)) && self.is_array_to_read(expr)
            {
                let shape = Shape {
                    null_elements: taker.null_elements,
                    ..Shape::default()
                };
                let wanted = self.kotlin_type(&taker.ty, shape, None);
                return Code::new(format!("{} as {wanted}", code.at(Level::As)), Level::As);
            }
            return code;
        };
        if from != to {
            if let Some(literal) = self.literal_as(expr, to) {
                return literal;
            }
        }
        let mut code = self.expr(expr);
        let needs_value = from != to || !taker.nullable || matches!(taker.ty, Ty::Primitive(_));
        if nullable && needs_value {
            code = code.not_null();
        }
        self.converted(code, from, to)
    }

    /// `5` for a `long` is `5`, for a `double` it is `5.0`.
    fn literal_as(&self, expr: &ast::Expr, to: PrimitiveType) -> Option<Code> {
        if !is_literal(expr) {
            return None;
        }
        let value = match self.constant(expr)? {
            Constant::Int(it) => i64::from(it),
            Constant::Long(it) => it,
            Constant::Char(it) if to == PrimitiveType::Int => {
                return Some(Code::whole(format!(
                    "{}.code",
                    quoted(&char::from_u32(u32::from(it))?.to_string(), '\'')
                )));
            }
            _ => return None,
        };
        let text = match to {
            PrimitiveType::Double => format!("{value}.0"),
            PrimitiveType::Float => format!("{value}f"),
            PrimitiveType::Long => format!("{value}L"),
            PrimitiveType::Char => return Some(Code::whole(format!("{value}.toChar()"))),
            PrimitiveType::Boolean => return None,
            _ => value.to_string(),
        };
        let level = if value < 0 {
            Level::Prefix
        } else {
            Level::Postfix
        };
        Some(Code::new(text, level))
    }

    /// A number of one type as one of another.
    fn converted(&self, code: Code, from: PrimitiveType, to: PrimitiveType) -> Code {
        use PrimitiveType::*;
        if from == to || from == Boolean || to == Boolean {
            return code;
        }
        let code = match (from, to) {
            (Char, Int) => return Code::whole(format!("{}.code", code.at(Level::Postfix))),
            (Char, _) => Code::whole(format!("{}.code", code.at(Level::Postfix))),
            (Double | Float, Byte | Short | Char) => code.call("toInt"),
            (Long | Byte | Short, Char) => code.call("toInt"),
            _ => code,
        };
        code.call(&format!("to{}", primitive(to)))
    }

    /// An expression as a number of a type.
    fn number(&mut self, expr: &ast::Expr, to: PrimitiveType) -> Code {
        self.given(expr, &Taker::new(Ty::Primitive(to), false))
    }

    /// An expression whose value isn't null.
    pub(super) fn value(&mut self, expr: &ast::Expr) -> Code {
        let code = self.expr(expr);
        let is_receiver = expr.syntax().parent().is_some_and(|it| {
            matches!(
                it.kind(),
                SyntaxKind::METHOD_CALL | SyntaxKind::FIELD_ACCESS
            )
        });
        let is_null_here = is_receiver && self.is_null_for_kotlin(expr);
        if (is_null_here || self.facts.can_be_null(expr)) && !is_null(expr) {
            code.not_null()
        } else {
            code
        }
    }

    /// A `T` without a bound, which Kotlin takes for a type with null.
    fn is_null_for_kotlin(&self, expr: &ast::Expr) -> bool {
        self.facts.is_unbounded(&self.type_of(expr)) && !self.facts.is_known_not_null(expr)
    }

    pub(super) fn condition(&mut self, expr: Option<ast::Expr>) -> Code {
        match expr {
            Some(expr) => self.value(&expr),
            None => Code::whole("true"),
        }
    }

    pub(super) fn expr(&mut self, expr: &ast::Expr) -> Code {
        match expr {
            ast::Expr::Literal(it) => self.literal(it),
            ast::Expr::NameExpr(it) => self.name(it),
            ast::Expr::ThisExpr(it) => match it.qualifier() {
                Some(outer) => Code::whole(format!("this@{}", self.last_name(outer.syntax()))),
                None => Code::whole("this"),
            },
            ast::Expr::SuperExpr(_) => Code::whole("super"),
            ast::Expr::ParenExpr(it) => {
                let Some(inner) = it.expr() else {
                    return Code::whole("()");
                };
                let inner = self.expr(&inner);
                if inner.level == Level::Postfix {
                    inner
                } else {
                    Code::whole(format!("({})", inner.text))
                }
            }
            ast::Expr::FieldAccess(it) => self.field_access(it),
            ast::Expr::MethodCall(it) => self.method_call(it),
            ast::Expr::NewExpr(it) => self.new_object(it),
            ast::Expr::ArrayCreationExpr(it) => self.new_array(it),
            ast::Expr::ArrayInitializer(it) => {
                let ty = self.type_of(expr);
                self.array_of(it, &ty)
            }
            ast::Expr::ArrayAccess(it) => {
                let (Some(array), Some(index)) = (it.array(), it.index()) else {
                    return self.fail(it.syntax(), "an access to an array has no index");
                };
                let array = self.value(&array).at(Level::Postfix);
                let index = self.number(&index, PrimitiveType::Int).text;
                Code::whole(format!("{array}[{index}]"))
            }
            ast::Expr::UnaryExpr(it) => self.unary(it),
            ast::Expr::PostfixExpr(it) => {
                let Some(operand) = it.operand() else {
                    return Code::whole("0");
                };
                let op = it
                    .op_token()
                    .map(|it| it.text().to_owned())
                    .unwrap_or_default();
                self.step(&operand, &op, false, it.syntax())
            }
            ast::Expr::BinaryExpr(it) => self.binary(it),
            ast::Expr::AssignExpr(it) => self.assigned_value(it),
            ast::Expr::ConditionalExpr(it) => {
                let taker = Taker::new(self.type_of(expr), true);
                self.conditional(it, &taker)
            }
            ast::Expr::InstanceofExpr(it) => self.instance_of(it),
            ast::Expr::CastExpr(it) => self.cast(it),
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) => {
                let ty = self.type_of(expr);
                self.function_value(expr, &ty, false)
            }
            ast::Expr::ClassLiteral(it) => self.class_literal(it),
            ast::Expr::SwitchExpr(it) => {
                let taker = Taker::new(self.type_of(expr), true);
                self.switch_value(it, &taker)
            }
            other => self.fail(
                other.syntax(),
                "this expression has no counterpart in Kotlin",
            ),
        }
    }

    fn last_name(&self, node: &SyntaxNode) -> String {
        let text = node.text().to_string();
        library::escaped(text.rsplit('.').next().unwrap_or_default().trim())
    }

    fn literal(&mut self, literal: &ast::Literal) -> Code {
        let Some(token) = literal.token() else {
            return Code::whole("null");
        };
        let text = token.text().to_owned();
        match token.kind() {
            SyntaxKind::STRING_LITERAL | SyntaxKind::CHAR_LITERAL | SyntaxKind::TEXT_BLOCK => {
                match self.constant(&ast::Expr::Literal(literal.clone())) {
                    Some(Constant::Str(it)) if token.kind() == SyntaxKind::TEXT_BLOCK => {
                        Code::whole(self.text_block(&it))
                    }
                    Some(Constant::Str(it)) => Code::whole(quoted(&it, '"')),
                    Some(Constant::Char(it)) => Code::whole(match char::from_u32(u32::from(it)) {
                        Some(it) => quoted(&it.to_string(), '\''),
                        None => format!("'\\u{it:04x}'"),
                    }),
                    // Annotations have no body to evaluate it in.
                    _ if token.kind() == SyntaxKind::STRING_LITERAL => {
                        Code::whole(text.replace('$', "\\$"))
                    }
                    _ => Code::whole(text),
                }
            }
            SyntaxKind::INT_LITERAL | SyntaxKind::LONG_LITERAL => {
                Code::whole(self.whole_number(&text))
            }
            SyntaxKind::DOUBLE_LITERAL | SyntaxKind::FLOAT_LITERAL => {
                let is_float = token.kind() == SyntaxKind::FLOAT_LITERAL;
                if text.starts_with("0x") || text.starts_with("0X") {
                    let value = self.constant(&ast::Expr::Literal(literal.clone()));
                    return match value {
                        Some(it) => Code::whole(it.render()),
                        None => Code::whole(text),
                    };
                }
                let digits = text.trim_end_matches(['d', 'D', 'f', 'F']);
                let (mut whole, exponent) = match digits.find(['e', 'E']) {
                    Some(at) => (digits[..at].to_owned(), &digits[at..]),
                    None => (digits.to_owned(), ""),
                };
                if whole.ends_with('.') {
                    whole.push('0');
                }
                if whole.starts_with('.') {
                    whole.insert(0, '0');
                }
                if !is_float && !whole.contains('.') && exponent.is_empty() {
                    whole.push_str(".0");
                }
                let end = if is_float { "f" } else { "" };
                Code::whole(format!("{whole}{exponent}{end}"))
            }
            _ => Code::whole(text),
        }
    }

    /// `0777`, and `0xFFFFFFFF` that is negative in Java.
    fn whole_number(&self, text: &str) -> String {
        let is_long = text.ends_with(['l', 'L']);
        let digits = text.trim_end_matches(['l', 'L']);
        let end = if is_long { "L" } else { "" };
        let clean = digits.replace('_', "").to_lowercase();
        let (radix, value) = if let Some(it) = clean.strip_prefix("0x") {
            (16, it.to_owned())
        } else if let Some(it) = clean.strip_prefix("0b") {
            (2, it.to_owned())
        } else if clean.len() > 1 && clean.starts_with('0') {
            (8, clean[1..].to_owned())
        } else {
            return format!("{digits}{end}");
        };
        let Ok(value) = u64::from_str_radix(&value, radix) else {
            return format!("{digits}{end}");
        };
        if is_long && value > i64::MAX as u64 {
            return if value == 1 << 63 {
                "Long.MIN_VALUE".to_owned()
            } else {
                format!("(-0x{:x}L)", (value as i64).unsigned_abs())
            };
        }
        if !is_long && value > i32::MAX as u64 {
            let value = value as u32 as i32;
            return if value == i32::MIN {
                "Int.MIN_VALUE".to_owned()
            } else {
                format!("(-0x{:x})", value.unsigned_abs())
            };
        }
        if radix == 8 {
            format!("{value}{end}")
        } else {
            format!("{digits}{end}")
        }
    }

    fn text_block(&self, value: &str) -> String {
        let has_margin = value
            .lines()
            .any(|it| it.starts_with(|it: char| !it.is_whitespace()));
        let is_plain = has_margin
            && !value.contains("\"\"\"")
            && !value.contains(['$', '\r', '\\'])
            && value.lines().all(|it| it.trim_end() == it);
        if !is_plain {
            return quoted(value, '"');
        }
        let indent = self.broken();
        let mut text = "\"\"\"".to_owned();
        for line in value.split('\n') {
            if line.is_empty() {
                text.push('\n');
            } else {
                text.push_str(&format!("{indent}{line}"));
            }
        }
        format!("{text}{indent}\"\"\".trimIndent()")
    }

    fn name(&mut self, expr: &ast::NameExpr) -> Code {
        let Some(name) = expr.name_ref() else {
            return Code::whole("");
        };
        self.named(&name, None)
    }

    /// A name, by what it means; `owner` is what stands before it.
    fn named(&mut self, name: &ast::NameRef, owner: Option<String>) -> Code {
        if let Some(place) = self.facts.place(name) {
            if let Some(other) = self.renamed.get(&place) {
                let other = other.clone();
                return match owner {
                    Some(owner) => Code::whole(format!("{owner}.{other}")),
                    None => Code::whole(other),
                };
            }
        }
        let text = library::escaped(&name.text());
        match self.facts.meaning(name).cloned() {
            Some(Definition::Field(field)) => {
                let class = self.binary_name(field.class);
                if let Some(constant) = library::constant(&class, &name.text()) {
                    return Code::whole(constant);
                }
                let flags = hir::field_flags(self.db, field);
                let is_static = flags.is_some_and(|it| it.is_static());
                if owner.is_none() && !is_static && self.is_behind_a_getter(field, name) {
                    let outer = self.class_name(field.class, None);
                    let outer = outer.rsplit('.').next().unwrap_or_default();
                    return Code::whole(format!("this@{outer}.{text}"));
                }
                if owner.is_none()
                    && is_static
                    && !self.sees_constants_of(field.class, name.syntax())
                {
                    let owner = self.static_owner(field.class, None);
                    return Code::whole(format!("{owner}.{text}"));
                }
            }
            Some(Definition::Class(class)) if owner.is_none() => {
                return Code::whole(self.static_owner(class, Some(name.syntax())));
            }
            _ => {}
        }
        match owner {
            Some(owner) => Code::whole(format!("{owner}.{text}")),
            None => Code::whole(text),
        }
    }

    /// Whether a class between a field and its use has a `getName()`, which is `name` in Kotlin.
    fn is_behind_a_getter(&self, field: hir::FieldId, name: &ast::NameRef) -> bool {
        let text = name.text().to_string();
        let Some(first) = text.chars().next() else {
            return false;
        };
        let getter = format!("get{}{}", first.to_uppercase(), &text[first.len_utf8()..]);
        let around = name.syntax().ancestors().filter_map(|it| {
            let declaration = ast::TypeDecl::cast(it)?;
            self.facts.sema.class_of_decl(self.file, &declaration)
        });
        let above = |class: hir::ClassId| {
            let mut all = vec![class];
            all.extend(hir::all_supers(self.db, class).iter().copied());
            all
        };
        around
            .take_while(|it| *it != field.class && !hir::is_subclass_of(self.db, *it, field.class))
            .flat_map(above)
            .any(|it| {
                hir::methods_named(self.db, it, &getter)
                    .into_iter()
                    .any(|idx| {
                        let sig = hir::method_sig(self.db, MethodId { class: it, idx });
                        sig.params.is_empty()
                    })
            })
    }

    /// The constants of an interface aren't inherited in Kotlin.
    fn sees_constants_of(&self, class: hir::ClassId, at: &SyntaxNode) -> bool {
        let in_this_file = hir::class_source_file(self.db, class) == Some(self.file);
        let is_interface = hir::class_data(self.db, class).is_some_and(|it| it.is_interface());
        if !in_this_file || !is_interface {
            return true;
        }
        at.ancestors()
            .filter_map(ast::TypeDecl::cast)
            .any(|it| self.facts.sema.class_of_decl(self.file, &it) == Some(class))
    }

    fn field_access(&mut self, access: &ast::FieldAccess) -> Code {
        let (Some(receiver), Some(name)) = (access.receiver(), access.name_ref()) else {
            return self.fail(access.syntax(), "a field has no name");
        };
        if let Some(Definition::Class(_)) = self.facts.meaning(&name) {
            let Some(Definition::Class(class)) = self.facts.meaning(&name).cloned() else {
                return Code::whole("");
            };
            return Code::whole(self.static_owner(class, Some(access.syntax())));
        }
        if matches!(self.type_of(&receiver), Ty::Array(_)) && name.text() == "length" {
            let array = self.value(&receiver).at(Level::Postfix);
            return Code::whole(format!("{array}.size"));
        }
        let field = match self.facts.meaning(&name) {
            Some(Definition::Field(field)) => Some(*field),
            _ => None,
        };
        if let Some(field) = field {
            let flags = hir::field_flags(self.db, field);
            self.can_reach(field.class, flags, access.syntax());
        }
        let owner = match self.class_meant(&receiver) {
            Some(class) => self.static_owner(class, Some(receiver.syntax())),
            None => {
                let is_static = field
                    .and_then(|it| hir::field_flags(self.db, it))
                    .is_some_and(|it| it.is_static());
                match field {
                    Some(field) if is_static => self.static_owner(field.class, None),
                    _ => self.value(&receiver).at(Level::Postfix),
                }
            }
        };
        self.named(&name, Some(owner))
    }

    fn unary(&mut self, expr: &ast::UnaryExpr) -> Code {
        let (Some(op), Some(operand)) = (expr.op_token(), expr.operand()) else {
            return self.fail(expr.syntax(), "an operator has no operand");
        };
        match op.kind() {
            SyntaxKind::BANG => {
                if let ast::Expr::InstanceofExpr(it) = bare(&operand) {
                    let code = self.instance_of(&it);
                    if let Some((value, class)) = code.text.split_once(" is ") {
                        if code.level == Level::Named && !value.contains(' ') {
                            return Code::new(format!("{value} !is {class}"), Level::Named);
                        }
                    }
                    return Code::new(format!("!{}", code.at(Level::Prefix)), Level::Prefix);
                }
                let operand = self.value(&operand).at(Level::Prefix);
                Code::new(format!("!{operand}"), Level::Prefix)
            }
            SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS => {
                self.step(&operand, op.text(), true, expr.syntax())
            }
            SyntaxKind::TILDE => {
                let promoted = self.promoted(&operand);
                self.number(&operand, promoted).call("inv")
            }
            _ => {
                let whole = ast::Expr::UnaryExpr(expr.clone());
                if is_literal(&whole) {
                    let digits = operand.syntax().text().to_string().replace('_', "");
                    if digits.eq_ignore_ascii_case("9223372036854775808l") {
                        return Code::whole("Long.MIN_VALUE");
                    }
                    if digits == "2147483648" {
                        return Code::whole("Int.MIN_VALUE");
                    }
                }
                let promoted = self.promoted(&operand);
                let operand = self.number(&operand, promoted).at(Level::Prefix);
                let gap = if operand.starts_with(op.text()) {
                    " "
                } else {
                    ""
                };
                Code::new(format!("{}{gap}{operand}", op.text()), Level::Prefix)
            }
        }
    }

    /// What a number is counted with.
    fn promoted(&self, operand: &ast::Expr) -> PrimitiveType {
        match self.unboxed(&self.type_of(operand)) {
            Some(it @ (PrimitiveType::Long | PrimitiveType::Float | PrimitiveType::Double)) => it,
            _ => PrimitiveType::Int,
        }
    }

    /// `i++` and its relatives.
    fn step(&mut self, operand: &ast::Expr, op: &str, first: bool, node: &SyntaxNode) -> Code {
        if self.facts.can_be_null(operand) {
            let code = self.expr(operand).at(Level::Postfix);
            let sign = &op[..1];
            if node.parent().is_some_and(|it| {
                matches!(it.kind(), SyntaxKind::EXPR_STMT | SyntaxKind::FOR_UPDATE)
            }) && is_pure(operand)
            {
                return Code::new(format!("{code} = {code}!! {sign} 1"), Level::Lowest);
            }
            return self.fail(node, "this counts something that can be null");
        }
        let code = self.expr(operand).at(Level::Postfix);
        if first {
            Code::new(format!("{op}{code}"), Level::Prefix)
        } else {
            Code::whole(format!("{code}{op}"))
        }
    }

    fn binary(&mut self, expr: &ast::BinaryExpr) -> Code {
        let (Some(lhs), Some(rhs), Some(op)) = (expr.lhs(), expr.rhs(), expr.op_kind()) else {
            return self.fail(expr.syntax(), "an operator has no operand");
        };
        let gap = {
            let breaks = expr
                .syntax()
                .children_with_tokens()
                .filter_map(|it| it.into_token())
                .any(|it| it.kind() == SyntaxKind::WHITESPACE && it.text().contains('\n'));
            if breaks {
                self.broken()
            } else {
                " ".to_owned()
            }
        };
        let (left, right) = (self.type_of(&lhs), self.type_of(&rhs));
        let (one, other) = (self.unboxed(&left), self.unboxed(&right));
        let join = |lhs: String, op: &str, rhs: String, level: Level| {
            Code::new(format!("{lhs} {op}{gap}{rhs}"), level)
        };
        let after = |level: Level| match level {
            Level::Or => Level::And,
            Level::And => Level::Equality,
            Level::Equality => Level::Comparison,
            Level::Comparison => Level::Named,
            Level::Infix => Level::Range,
            Level::Sum => Level::Product,
            Level::Product => Level::As,
            other => other,
        };
        match op {
            SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE => {
                let (text, level) = if op == SyntaxKind::AMP_AMP {
                    ("&&", Level::And)
                } else {
                    ("||", Level::Or)
                };
                let lhs = self.value(&lhs).at(level);
                let rhs = self.value(&rhs).at(after(level));
                join(lhs, text, rhs, level)
            }
            SyntaxKind::EQ_EQ | SyntaxKind::NEQ => {
                let is_equal = op == SyntaxKind::EQ_EQ;
                let level = Level::Equality;
                let of_null = is_null(&lhs) || is_null(&rhs);
                let is_primitive =
                    matches!(left, Ty::Primitive(_)) || matches!(right, Ty::Primitive(_));
                if let (Some(one), Some(other), true) = (one, other, is_primitive && one != other) {
                    let common = common_number(one, other);
                    let lhs = self.number(&lhs, common).at(level);
                    let rhs = self.number(&rhs, common).at(after(level));
                    return join(lhs, if is_equal { "==" } else { "!=" }, rhs, level);
                }
                let by_value = of_null || one.is_some() || other.is_some();
                let text = match (is_equal, by_value) {
                    (true, true) => "==",
                    (false, true) => "!=",
                    (true, false) => "===",
                    (false, false) => "!==",
                };
                let lhs = self.expr(&lhs).at(level);
                let rhs = self.expr(&rhs).at(after(level));
                join(lhs, text, rhs, level)
            }
            SyntaxKind::LT | SyntaxKind::GT | SyntaxKind::LT_EQ | SyntaxKind::GT_EQ => {
                let level = Level::Comparison;
                let text = match op {
                    SyntaxKind::LT => "<",
                    SyntaxKind::GT => ">",
                    SyntaxKind::LT_EQ => "<=",
                    _ => ">=",
                };
                let (lhs, rhs) = self.counted(&lhs, one, &rhs, other);
                join(lhs.at(after(level)), text, rhs.at(after(level)), level)
            }
            SyntaxKind::PLUS if self.is_string(&left) || self.is_string(&right) => {
                let level = Level::Sum;
                let mut first = self.expr(&lhs);
                if !self.is_string(&left) || is_null(&lhs) {
                    first = if one.is_none() && self.facts.can_be_null(&lhs) {
                        Code::whole(format!("{}.toString()", first.at(Level::Postfix)))
                    } else {
                        first.call("toString")
                    };
                }
                let rhs = self.expr(&rhs).at(after(level));
                join(first.at(level), "+", rhs, level)
            }
            SyntaxKind::PLUS
            | SyntaxKind::MINUS
            | SyntaxKind::STAR
            | SyntaxKind::SLASH
            | SyntaxKind::PERCENT => {
                let (text, level) = match op {
                    SyntaxKind::PLUS => ("+", Level::Sum),
                    SyntaxKind::MINUS => ("-", Level::Sum),
                    SyntaxKind::STAR => ("*", Level::Product),
                    SyntaxKind::SLASH => ("/", Level::Product),
                    _ => ("%", Level::Product),
                };
                let both_chars =
                    one == Some(PrimitiveType::Char) && other == Some(PrimitiveType::Char);
                let (lhs, rhs) = if both_chars && op == SyntaxKind::MINUS {
                    (self.value(&lhs), self.value(&rhs))
                } else {
                    (self.countable(&lhs, one), self.countable(&rhs, other))
                };
                join(lhs.at(level), text, rhs.at(after(level)), level)
            }
            SyntaxKind::AMP | SyntaxKind::PIPE | SyntaxKind::CARET => {
                let text = match op {
                    SyntaxKind::AMP => "and",
                    SyntaxKind::PIPE => "or",
                    _ => "xor",
                };
                let level = Level::Infix;
                let (lhs, rhs) = if one == Some(PrimitiveType::Boolean) {
                    (self.value(&lhs), self.value(&rhs))
                } else {
                    let common = match (one, other) {
                        (Some(one), Some(other)) => common_number(one, other),
                        _ => PrimitiveType::Int,
                    };
                    (self.number(&lhs, common), self.number(&rhs, common))
                };
                join(lhs.at(level), text, rhs.at(after(level)), level)
            }
            SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR => {
                let text = match op {
                    SyntaxKind::SHL => "shl",
                    SyntaxKind::SHR => "shr",
                    _ => "ushr",
                };
                let level = Level::Infix;
                let of = self.promoted(&lhs);
                let lhs = self.number(&lhs, of).at(level);
                let rhs = self.number(&rhs, PrimitiveType::Int).at(after(level));
                join(lhs, text, rhs, level)
            }
            _ => self.fail(expr.syntax(), "this operator has no counterpart in Kotlin"),
        }
    }

    /// The operand of `+` and the like: a `char` counts as its number.
    fn countable(&mut self, expr: &ast::Expr, ty: Option<PrimitiveType>) -> Code {
        match ty {
            Some(PrimitiveType::Char) => self.number(expr, PrimitiveType::Int),
            _ => self.value(expr),
        }
    }

    fn counted(
        &mut self,
        lhs: &ast::Expr,
        one: Option<PrimitiveType>,
        rhs: &ast::Expr,
        other: Option<PrimitiveType>,
    ) -> (Code, Code) {
        if one == other {
            return (self.value(lhs), self.value(rhs));
        }
        (self.countable(lhs, one), self.countable(rhs, other))
    }

    /// `a = b` where its value is needed.
    fn assigned_value(&mut self, expr: &ast::AssignExpr) -> Code {
        let (Some(lhs), Some(rhs)) = (expr.lhs(), expr.rhs()) else {
            return self.fail(expr.syntax(), "an assignment has no value");
        };
        if expr
            .op_token()
            .is_some_and(|it| it.kind() == SyntaxKind::EQ)
        {
            let taker = self.taker_of(&lhs);
            let value = self.given(&rhs, &taker).at(Level::Postfix);
            let to = self.assigned(&lhs);
            return Code::whole(format!("{value}.also {{ {to} = it }}"));
        }
        let assignment = self.compound(expr, &lhs, &rhs);
        let to = self.assigned(&lhs);
        if !is_pure(&lhs) {
            return self.fail(
                expr.syntax(),
                "this assignment is part of a larger expression",
            );
        }
        Code::whole(format!("run {{ {assignment}; {to} }}"))
    }

    /// What an assignment writes to.
    fn assigned(&mut self, lhs: &ast::Expr) -> String {
        self.expr(&bare(lhs)).text
    }

    fn taker_of(&self, lhs: &ast::Expr) -> Taker {
        let nullable = match bare(lhs) {
            ast::Expr::ArrayAccess(it) => it
                .array()
                .and_then(|it| self.facts.place_of(&it))
                .is_none_or(|it| self.facts.has_null_elements(it)),
            other => self
                .facts
                .place_of(&other)
                .is_none_or(|it| self.facts.is_nullable(it)),
        };
        Taker::new(self.type_of(lhs), nullable)
    }

    /// An assignment as a statement.
    pub(super) fn assignment(&mut self, expr: &ast::AssignExpr) -> String {
        let (Some(lhs), Some(rhs)) = (expr.lhs(), expr.rhs()) else {
            return self.fail(expr.syntax(), "an assignment has no value").text;
        };
        if expr.op_token().is_none_or(|it| it.kind() != SyntaxKind::EQ) {
            return self.compound(expr, &lhs, &rhs);
        }
        // `a = b = c` is two statements.
        if let ast::Expr::AssignExpr(inner) = bare(&rhs) {
            let simple = inner
                .op_token()
                .is_some_and(|it| it.kind() == SyntaxKind::EQ);
            let inner_lhs = inner.lhs();
            if let Some(inner_lhs) = inner_lhs.filter(|it| simple && is_pure(it) && is_pure(&lhs)) {
                let first = self.assignment(&inner);
                if let Some(it) = self.before.last_mut() {
                    it.push(first);
                }
                let taker = self.taker_of(&lhs);
                let value = self.given(&inner_lhs, &taker).text;
                let to = self.assigned(&lhs);
                return format!("{to} = {value}");
            }
        }
        let taker = self.taker_of(&lhs);
        let value = self.given(&rhs, &taker).text;
        let to = self.assigned(&lhs);
        format!("{to} = {value}")
    }

    /// `a += b`
    fn compound(&mut self, expr: &ast::AssignExpr, lhs: &ast::Expr, rhs: &ast::Expr) -> String {
        let op = expr.op_token().map(|it| it.kind());
        let (left, right) = (self.type_of(lhs), self.type_of(rhs));
        if self.is_string(&left) {
            let value = self.expr(rhs).text;
            let to = self.assigned(lhs);
            return format!("{to} += {value}");
        }
        let (Some(left), Some(right)) = (self.unboxed(&left), self.unboxed(&right)) else {
            return self
                .fail(expr.syntax(), "the types of this assignment aren't known")
                .text;
        };
        let nullable = self.facts.can_be_null(lhs);
        let (text, is_word) = match op {
            Some(SyntaxKind::PLUS_EQ) => ("+", false),
            Some(SyntaxKind::MINUS_EQ) => ("-", false),
            Some(SyntaxKind::STAR_EQ) => ("*", false),
            Some(SyntaxKind::SLASH_EQ) => ("/", false),
            Some(SyntaxKind::PERCENT_EQ) => ("%", false),
            Some(SyntaxKind::AMP_EQ) => ("and", true),
            Some(SyntaxKind::PIPE_EQ) => ("or", true),
            Some(SyntaxKind::CARET_EQ) => ("xor", true),
            Some(SyntaxKind::SHL_EQ) => ("shl", true),
            Some(SyntaxKind::SHR_EQ) => ("shr", true),
            _ => ("ushr", true),
        };
        let is_shift = text.contains("sh");
        let small = |it: PrimitiveType| match it {
            PrimitiveType::Byte | PrimitiveType::Short | PrimitiveType::Char => PrimitiveType::Int,
            other => other,
        };
        let common = match (left, is_shift) {
            (PrimitiveType::Boolean, _) => PrimitiveType::Boolean,
            (_, true) => small(left),
            _ => common_number(left, right),
        };
        let of_value = if is_shift { PrimitiveType::Int } else { common };
        if !is_word && common == left && !nullable {
            let value = self.countable(rhs, Some(right)).text;
            let to = self.assigned(lhs);
            return format!("{to} {text}= {value}");
        }
        let level = match text {
            "+" | "-" => Level::Sum,
            "*" | "/" | "%" => Level::Product,
            _ => Level::Infix,
        };
        let after = match level {
            Level::Sum => Level::Product,
            Level::Product => Level::As,
            _ => Level::Range,
        };
        let value = if is_word {
            self.number(rhs, of_value)
        } else {
            self.countable(rhs, Some(right))
        };
        let value = value.at(after);
        let calculated = |this: &Self, own: &str| {
            let own = if nullable {
                format!("{own}!!")
            } else {
                own.to_owned()
            };
            let own = this.converted(
                Code::whole(own),
                left,
                if is_word { common } else { small(left) },
            );
            let sum = Code::new(format!("{} {text} {value}", own.at(level)), level);
            this.converted(sum, common, left).text
        };
        if is_pure(lhs) {
            let to = self.assigned(lhs);
            return format!("{to} = {}", calculated(self, &to));
        }
        match bare(lhs) {
            ast::Expr::ArrayAccess(it) => {
                let (Some(array), Some(index)) = (it.array(), it.index()) else {
                    return String::new();
                };
                if !is_pure(&array) {
                    return self
                        .fail(expr.syntax(), "the array would be computed twice")
                        .text;
                }
                let array = self.value(&array).at(Level::Postfix);
                let index = self.number(&index, PrimitiveType::Int).at(Level::Postfix);
                let own = format!("{array}[index]");
                format!(
                    "{index}.let {{ index -> {own} = {} }}",
                    calculated(self, &own)
                )
            }
            ast::Expr::FieldAccess(it) => {
                let (Some(receiver), Some(name)) = (it.receiver(), it.name_ref()) else {
                    return String::new();
                };
                let receiver = self.value(&receiver).at(Level::Postfix);
                let own = self.named(&name, Some("it".to_owned())).text;
                format!("{receiver}.let {{ {own} = {} }}", calculated(self, &own))
            }
            _ => {
                self.fail(expr.syntax(), "this would be computed twice")
                    .text
            }
        }
    }

    fn conditional(&mut self, expr: &ast::ConditionalExpr, taker: &Taker) -> Code {
        let (Some(condition), Some(then), Some(other)) =
            (expr.condition(), expr.then_expr(), expr.else_expr())
        else {
            return self.fail(expr.syntax(), "a condition has no value");
        };
        let own = self.type_of(&ast::Expr::ConditionalExpr(expr.clone()));
        // `cond ? 1 : 2L` is a `long` before it is given to anything.
        let inner = match (&own, self.unboxed(&taker.ty)) {
            (Ty::Primitive(own), Some(to)) if *own != to => Taker::new(Ty::Primitive(*own), false),
            (Ty::Primitive(_), None) => Taker::new(own.clone(), false),
            _ => taker.clone(),
        };
        if let ast::Expr::BinaryExpr(it) = bare(&condition) {
            let is_check = |value: &ast::Expr, kind: SyntaxKind| {
                let sides = (it.lhs(), it.rhs());
                let checked = match sides {
                    (Some(one), Some(two)) if is_null(&two) => one,
                    (Some(one), Some(two)) if is_null(&one) => two,
                    _ => return false,
                };
                it.op_kind() == Some(kind)
                    && matches!(bare(value), ast::Expr::NameExpr(_))
                    && checked.syntax().text() == value.syntax().text()
            };
            let pair = if is_check(&then, SyntaxKind::NEQ) {
                Some((&then, &other))
            } else if is_check(&other, SyntaxKind::EQ_EQ) {
                Some((&other, &then))
            } else {
                None
            };
            if let Some((value, instead)) = pair {
                if self.type_of(value) == own && !is_null(instead) {
                    let value = self.expr(value).at(Level::Elvis);
                    let instead = self.given(instead, &inner).at(Level::Infix);
                    return Code::new(format!("{value} ?: {instead}"), Level::Elvis);
                }
            }
        }
        let gap = if breaks_line_before(then.syntax()) || breaks_line_before(other.syntax()) {
            self.broken()
        } else {
            " ".to_owned()
        };
        let condition = self.condition(Some(condition)).text;
        let then = self.given(&then, &inner).text;
        let other = self.given(&other, &inner).text;
        let code = Code::new(
            format!("if ({condition}) {then}{gap}else {other}"),
            Level::Lowest,
        );
        match (&own, self.unboxed(&taker.ty)) {
            (Ty::Primitive(own), Some(to)) => self.converted(code, *own, to),
            _ => code,
        }
    }

    fn cast(&mut self, expr: &ast::CastExpr) -> Code {
        let (Some(ty), Some(value)) = (expr.ty(), expr.expr()) else {
            return self.fail(expr.syntax(), "a cast has no type");
        };
        let to = self.facts.sema.resolve_type(self.file, &ty);
        if matches!(ty, ast::Type::IntersectionType(_)) {
            return self.fail(expr.syntax(), "Kotlin can't cast to two types at once");
        }
        if matches!(
            bare(&value),
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)
        ) {
            return self.function_value(&bare(&value), &to, false);
        }
        let from = self.type_of(&value);
        if let (Ty::Primitive(target), Some(source)) = (&to, self.unboxed(&from)) {
            if let Some(it) = self
                .literal_as(&value, *target)
                .filter(|_| *target != PrimitiveType::Char)
            {
                let fits = match (*target, self.constant(&value)) {
                    (PrimitiveType::Byte, Some(Constant::Int(it))) => i8::try_from(it).is_ok(),
                    (PrimitiveType::Short, Some(Constant::Int(it))) => i16::try_from(it).is_ok(),
                    (PrimitiveType::Int, _) => true,
                    (PrimitiveType::Double | PrimitiveType::Float, _) => true,
                    _ => false,
                };
                if fits && !matches!(target, PrimitiveType::Byte | PrimitiveType::Short) {
                    return it;
                }
            }
            let code = self.value(&value);
            return self.converted(code, source, *target);
        }
        let shape = Shape {
            nullable: self.facts.is_cast_to_nullable(expr),
            ..Shape::default()
        };
        let target = self.type_with(&ty, shape, 0);
        let boxes = matches!(from, Ty::Primitive(_)) && self.unboxed(&to).is_none();
        let value = self.expr(&value).at(Level::As);
        let code = Code::new(format!("{value} as {target}"), Level::As);
        if boxes && self.is_class(&to, "java/lang/Object") {
            return Code::new(format!("{value} as Any"), Level::As);
        }
        code
    }

    fn class_literal(&mut self, expr: &ast::ClassLiteral) -> Code {
        let ty = match (expr.ty(), expr.expr()) {
            (Some(ty), _) => self.facts.sema.resolve_type(self.file, &ty),
            (None, Some(it)) => match self.class_meant(&it) {
                Some(class) => Ty::class(class),
                None => return self.fail(expr.syntax(), "this class isn't known"),
            },
            _ => return self.fail(expr.syntax(), "this class isn't known"),
        };
        let in_annotation = expr
            .syntax()
            .ancestors()
            .any(|it| it.kind() == SyntaxKind::ANNOTATION);
        let end = if in_annotation { "" } else { ".java" };
        Code::whole(match &ty {
            Ty::Void => "Void.TYPE".to_owned(),
            Ty::Primitive(it) if in_annotation => format!("{}::class", primitive(*it)),
            Ty::Primitive(it) => format!("{}::class.javaPrimitiveType!!", primitive(*it)),
            Ty::Array(_) => {
                format!(
                    "{}::class{end}",
                    self.kotlin_type(&ty, Shape::default(), None)
                )
            }
            Ty::Class(class, _) => {
                let binary = self.binary_name(*class);
                let boxed = self.unboxed(&ty).is_some();
                let name = match library::kotlin_class(&binary) {
                    Some(name) => name.replace("Mutable", ""),
                    None => {
                        let written = expr.ty();
                        self.class_name(*class, written.as_ref())
                    }
                };
                if boxed && !in_annotation {
                    format!("{name}::class.javaObjectType")
                } else {
                    format!("{name}::class{end}")
                }
            }
            _ => return self.fail(expr.syntax(), "this class isn't known"),
        })
    }

    fn instance_of(&mut self, expr: &ast::InstanceofExpr) -> Code {
        let Some(value) = expr.expr() else {
            return self.fail(expr.syntax(), "`instanceof` has no value");
        };
        if let Some(ty) = expr.ty() {
            let stable = self.stable(&value);
            if let Some(element) = self.array_element(&ty) {
                let Some(subject) = stable.or_else(|| self.name_first(expr, &value)) else {
                    return self.fail(expr.syntax(), "the value would be computed too early");
                };
                return is_array_of(&subject, &element);
            }
            let class = self.checked_type(&ty);
            let value = self.expr(&value).at(Level::Elvis);
            return Code::new(format!("{value} is {class}"), Level::Named);
        }
        let Some(pattern) = expr.pattern() else {
            return self.fail(expr.syntax(), "`instanceof` has no type");
        };
        let stable = self.stable(&value);
        let subject = match stable {
            Some(subject) => subject,
            None => {
                // The value gets a name in front of the statement, if nothing runs before it.
                let ast::Pattern::TypePattern(it) = &pattern else {
                    let Some(name) = self.name_first(expr, &value) else {
                        return self.fail(expr.syntax(), "the value would be computed too early");
                    };
                    return self.matches(&pattern, &name);
                };
                let (Some(ty), Some(name)) = (it.ty(), it.name()) else {
                    return self.fail(expr.syntax(), "a pattern has no name");
                };
                let class = self.type_with(&ty, Shape::default(), 0);
                let code = self.expr(&value).at(Level::As);
                if self.is_first(expr.syntax()) {
                    let own = self.declare_name(&name);
                    self.put_before(format!("val {own} = {code} as? {class}"));
                    return Code::new(format!("{own} != null"), Level::Equality);
                }
                let own = self.declare_name(&name);
                self.renamed
                    .insert(name.syntax().text_range(), format!("{own}!!"));
                self.put_before(format!("var {own}: {class}? = null"));
                return Code::new(
                    format!("({code} as? {class}).also {{ {own} = it }} != null"),
                    Level::Equality,
                );
            }
        };
        self.matches(&pattern, &subject)
    }

    fn put_before(&mut self, line: String) {
        if let Some(lines) = self.before.last_mut() {
            lines.push(line);
        }
    }

    /// Gives a value a name in front of the statement.
    fn name_first(&mut self, expr: &ast::InstanceofExpr, value: &ast::Expr) -> Option<String> {
        if !self.is_first(expr.syntax()) {
            return None;
        }
        let code = self.expr(value).text;
        let name = self.declare("subject");
        self.put_before(format!("val {name} = {code}"));
        Some(name)
    }

    /// Whether nothing in the statement is computed before `node`, and it is computed once.
    fn is_first(&self, node: &SyntaxNode) -> bool {
        let mut child = node.clone();
        while let Some(parent) = child.parent() {
            match parent.kind() {
                SyntaxKind::PAREN_EXPR | SyntaxKind::UNARY_EXPR => {}
                SyntaxKind::BINARY_EXPR | SyntaxKind::CONDITIONAL_EXPR => {
                    if parent.first_child().as_ref() != Some(&child) {
                        return false;
                    }
                }
                SyntaxKind::IF_STMT => {
                    return parent.parent().is_none_or(|it| {
                        it.kind() != SyntaxKind::IF_STMT || {
                            ast::IfStmt::cast(it)
                                .and_then(|it| it.else_branch())
                                .is_none_or(|it| it.syntax() != &parent)
                        }
                    })
                }
                SyntaxKind::RETURN_STMT | SyntaxKind::EXPR_STMT => return true,
                SyntaxKind::VARIABLE_DECLARATOR => {
                    return parent
                        .parent()
                        .is_some_and(|it| it.kind() == SyntaxKind::LOCAL_VAR_DECL)
                }
                _ => return false,
            }
            child = parent;
        }
        false
    }

    /// The text of a value that stays the same, so that Kotlin remembers its type.
    pub(super) fn stable(&mut self, value: &ast::Expr) -> Option<String> {
        let value = bare(value);
        match &value {
            ast::Expr::ThisExpr(it) if it.qualifier().is_none() => Some("this".to_owned()),
            ast::Expr::NameExpr(it) => {
                let place = self.facts.place(&it.name_ref()?)?;
                let declaration = self.facts.declaration(place)?;
                let is_field = declaration
                    .parent()
                    .is_some_and(|it| it.kind() == SyntaxKind::FIELD_DECL);
                if self.facts.is_written(place) || is_field {
                    return None;
                }
                Some(self.expr(&value).text)
            }
            _ => None,
        }
    }

    /// The elements that a check for an array has to ask for.
    pub(super) fn array_element(&self, ty: &ast::Type) -> Option<String> {
        match self.facts.sema.resolve_type(self.file, ty) {
            Ty::Array(element)
                if !matches!(*element, Ty::Primitive(_))
                    && !self.is_class(&element, "java/lang/Object") =>
            {
                Some(self.kotlin_type(&element, Shape::default(), None))
            }
            _ => None,
        }
    }

    /// The type after `is`: its arguments can't be checked.
    pub(super) fn checked_type(&self, ty: &ast::Type) -> String {
        let resolved = self.facts.sema.resolve_type(self.file, ty);
        if matches!(&resolved, Ty::Array(it) if self.is_class(it, "java/lang/Object")) {
            return "Array<*>".to_owned();
        }
        let Ty::Class(class, args) = &resolved else {
            return self.plain_type(ty);
        };
        let own = hir::class_data(self.db, *class).map_or(0, |it| it.type_params.len());
        if own > 0 && !args.is_empty() {
            let written = self.kotlin_type(&Ty::class(*class), Shape::default(), Some(ty));
            let name = written.split('<').next().unwrap_or_default();
            let name = name.replace("Mutable", "");
            return format!("{name}<{}>", vec!["*"; own].join(", "));
        }
        let text = self.kotlin_type(&resolved, Shape::default(), Some(ty));
        text.replace("<Any?", "<*")
            .replace(", Any?", ", *")
            .replace("Mutable", "")
    }

    /// Whether `subject` matches a pattern, whose names stand for its parts from now on.
    pub(super) fn matches(&mut self, pattern: &ast::Pattern, subject: &str) -> Code {
        match pattern {
            ast::Pattern::UnnamedPattern(_) => Code::whole("true"),
            ast::Pattern::TypePattern(it) => {
                let (Some(ty), Some(name)) = (it.ty(), it.name()) else {
                    return self.fail(pattern.syntax(), "a pattern has no type");
                };
                let place = name.syntax().text_range();
                if self.facts.is_written(place) {
                    return self.fail(pattern.syntax(), "the name of a pattern gets a new value");
                }
                let class = self.checked_type(&ty);
                let is_simple = !subject.contains(['.', '(', ' ']);
                let full = self.plain_type(&ty);
                let own = if is_simple && full.replace("Mutable", "") == class {
                    subject.to_owned()
                } else {
                    format!("({subject} as {full})")
                };
                self.renamed.insert(place, own);
                if let Some(element) = self.array_element(&ty) {
                    return is_array_of(subject, &element);
                }
                Code::new(format!("{subject} is {class}"), Level::Named)
            }
            ast::Pattern::RecordPattern(it) => {
                let Some(ty) = it.ty() else {
                    return self.fail(pattern.syntax(), "a pattern has no type");
                };
                let resolved = self.facts.sema.resolve_type(self.file, &ty);
                let Some(class) = resolved.as_class() else {
                    return self.fail(pattern.syntax(), "this record isn't known");
                };
                let own_file = hir::class_source_file(self.db, class) == Some(self.file);
                let components: Vec<(String, Ty)> = hir::class_data(self.db, class)
                    .into_iter()
                    .flat_map(|it| {
                        let fields = it.fields.iter().enumerate();
                        let fields = fields.filter(|(_, it)| !it.flags.is_static());
                        fields
                            .map(|(idx, it)| {
                                let id = hir::FieldId {
                                    class,
                                    idx: idx as u32,
                                };
                                (it.name.to_string(), hir::field_ty(self.db, id))
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let mut text = format!("{subject} is {}", self.checked_type(&ty));
                let mut level = Level::Named;
                for (part, (name, declared)) in it.patterns().zip(components) {
                    let end = if own_file { "" } else { "()" };
                    let value = format!("{subject}.{}{end}", library::escaped(&name));
                    if let ast::Pattern::UnnamedPattern(_) = &part {
                        continue;
                    }
                    if let ast::Pattern::TypePattern(it) = &part {
                        let wanted = it
                            .ty()
                            .map(|it| self.facts.sema.resolve_type(self.file, &it));
                        let is_total = wanted.as_ref().is_none_or(|it| {
                            it.is_unknown()
                                || *it == declared
                                || matches!(declared, Ty::TypeParam(_)) && it.is_unknown()
                        });
                        if is_total {
                            if let Some(name) = it.name() {
                                self.renamed.insert(name.syntax().text_range(), value);
                            }
                            continue;
                        }
                    }
                    let inner = self.matches(&part, &value).at(Level::Equality);
                    text = format!("{text} && {inner}");
                    level = Level::And;
                }
                Code::new(text, level)
            }
        }
    }

    fn new_array(&mut self, expr: &ast::ArrayCreationExpr) -> Code {
        let whole = ast::Expr::ArrayCreationExpr(expr.clone());
        let ty = self.type_of(&whole);
        if let Some(it) = expr.initializer() {
            return self.array_of(&it, &ty);
        }
        let sizes: Vec<ast::Expr> = expr.dims().filter_map(|it| it.expr()).collect();
        let null_elements = self
            .array_taker(expr.syntax())
            .is_some_and(|it| self.facts.has_null_elements(it));
        self.array_with(&ty, &sizes, null_elements)
    }

    /// The declaration that gets a new array.
    fn array_taker(&self, node: &SyntaxNode) -> Option<Place> {
        let parent = node.parent()?;
        match parent.kind() {
            SyntaxKind::VARIABLE_DECLARATOR => Some(
                ast::VariableDeclarator::cast(parent)?
                    .name()?
                    .syntax()
                    .text_range(),
            ),
            SyntaxKind::ASSIGN_EXPR => self.facts.place_of(&ast::AssignExpr::cast(parent)?.lhs()?),
            SyntaxKind::CONDITIONAL_EXPR | SyntaxKind::PAREN_EXPR => self.array_taker(&parent),
            _ => None,
        }
    }

    fn array_with(&mut self, ty: &Ty, sizes: &[ast::Expr], null_elements: bool) -> Code {
        let Ty::Array(element) = ty else {
            return Code::whole("arrayOf()");
        };
        let Some((size, rest)) = sizes.split_first() else {
            return Code::whole("arrayOf()");
        };
        let size_code = self.number(size, PrimitiveType::Int).text;
        if let Ty::Primitive(it) = &**element {
            return Code::whole(format!("{}Array({size_code})", primitive(*it)));
        }
        if !rest.is_empty() {
            let inner = self.array_with(element, rest, null_elements).text;
            return Code::whole(format!("Array({size_code}) {{ {inner} }}"));
        }
        let of_element = Shape {
            nullable: null_elements && size.syntax().text() == "0",
            ..Shape::default()
        };
        let element = self.kotlin_type(element, of_element, None);
        if size.syntax().text() == "0" {
            return Code::whole(format!("emptyArray<{element}>()"));
        }
        let nulls = format!("arrayOfNulls<{element}>({size_code})");
        if null_elements {
            Code::whole(nulls)
        } else {
            Code::new(format!("{nulls} as Array<{element}>"), Level::As)
        }
    }

    /// `{1, 2}`
    fn array_of(&mut self, list: &ast::ArrayInitializer, ty: &Ty) -> Code {
        let in_annotation = list
            .syntax()
            .ancestors()
            .any(|it| it.kind() == SyntaxKind::ANNOTATION);
        let element = match ty {
            Ty::Array(element) => (**element).clone(),
            _ => Ty::Unknown,
        };
        let taker = Taker::new(element.clone(), true);
        let mut text = String::new();
        let values: Vec<ast::Expr> = list.exprs().collect();
        let has_null = values.iter().any(|it| self.facts.can_be_null(it));
        for (idx, value) in values.iter().enumerate() {
            let breaks = breaks_line_before(value.syntax());
            if idx > 0 {
                text.push(',');
            }
            if breaks {
                text.push_str(&self.broken());
            } else if idx > 0 {
                text.push(' ');
            }
            text.push_str(&self.given(value, &taker).text);
        }
        if text.starts_with('\n') {
            text.push_str(&format!("\n{}", "    ".repeat(self.indent)));
        }
        if in_annotation {
            return Code::whole(format!("[{text}]"));
        }
        match &element {
            Ty::Primitive(it) => {
                let name = primitive(*it).to_lowercase();
                Code::whole(format!("{name}ArrayOf({text})"))
            }
            Ty::Unknown => Code::whole(format!("arrayOf({text})")),
            element => {
                let shape = Shape {
                    nullable: has_null,
                    ..Shape::default()
                };
                let element = self.kotlin_type(element, shape, None);
                Code::whole(format!("arrayOf<{element}>({text})"))
            }
        }
    }

    // Calls.

    fn type_arguments(&self, list: Option<ast::TypeArgList>) -> String {
        let args: Vec<String> = list
            .into_iter()
            .flat_map(|it| it.args())
            .map(|it| self.plain_type(&it))
            .collect();
        if args.is_empty() {
            String::new()
        } else {
            format!("<{}>", args.join(", "))
        }
    }

    /// The arguments of a call with their parentheses. A lambda at the end stands behind them.
    pub(super) fn arguments(&mut self, list: &ast::ArgList, target: Option<MethodId>) -> String {
        let args: Vec<ast::Expr> = list.args().collect();
        let sig = target.map(|it| hir::method_sig(self.db, it));
        let places = target
            .map(|it| self.facts.parameters(it))
            .unwrap_or_default();
        let is_marked = target.is_some_and(|it| ide_diagnostics::is_null_marked(self.db, it.class));
        let in_kotlin = target.is_some_and(|it| {
            let classes = library::declaring_classes(self.db, it);
            classes.iter().any(|it| library::kotlin_class(it).is_some())
        });
        let of_nulls = list
            .syntax()
            .parent()
            .and_then(ast::MethodCall::cast)
            .and_then(|it| self.facts.place_of(&it.receiver()?))
            .is_some_and(|it| self.facts.has_null_elements(it));
        let is_ambiguous = target.is_some_and(|it| self.has_namesake(it, args.len()));
        let known = target.map(|it| ide_diagnostics::method_nullness(self.db, it).1);
        let mut texts: Vec<(bool, String)> = Vec::new();
        let mut behind = String::new();
        for (idx, arg) in args.iter().enumerate() {
            let last = sig
                .as_ref()
                .map_or(0, |it| it.params.len().saturating_sub(1));
            let is_variable = sig.as_ref().is_some_and(|it| it.varargs) && idx >= last;
            let declared = sig
                .as_ref()
                .and_then(|it| it.params.get(if is_variable { last } else { idx }))
                .cloned()
                .unwrap_or(Ty::Unknown);
            let place = places.get(if is_variable { last } else { idx }).copied();
            let mut spread = "";
            let mut taken = declared.clone();
            if is_variable {
                let gives_array = args.len() == last + 1
                    && matches!(self.type_of(arg), Ty::Array(_) | Ty::Null)
                    && !self.is_one_of_many(arg, &declared);
                if gives_array {
                    spread = "*";
                } else if let Ty::Array(element) = &declared {
                    taken = (**element).clone();
                }
            }
            let inner = bare(arg);
            if matches!(inner, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                let actual = self.type_of(&inner);
                let ty = if actual.is_unknown() { taken } else { actual };
                let code = self.function_value(&inner, &ty, !is_ambiguous);
                let is_last = sig.as_ref().is_none_or(|it| it.params.len() == idx + 1);
                if is_last && code.text.starts_with('{') && !is_variable {
                    behind = format!(" {}", code.text);
                    continue;
                }
                texts.push((breaks_line_before(arg.syntax()), code.text));
                continue;
            }
            let nullable = match place {
                Some(place) if !spread.is_empty() => {
                    _ = place;
                    false
                }
                Some(place) => self.facts.is_nullable(place),
                None if known.as_ref().and_then(|it| it.get(idx))
                    == Some(&NullAnnotation::NotNull) =>
                {
                    false
                }
                None if matches!(taken, Ty::TypeParam(_)) => of_nulls || !in_kotlin && !is_marked,
                None => !in_kotlin && spread.is_empty() && !(is_variable && is_marked),
            };
            let taker = Taker {
                ty: taken,
                nullable,
                reads_array: !spread.is_empty() || place.is_none_or(|it| self.is_only_read(it)),
                null_elements: place.is_some_and(|it| self.facts.has_null_elements(it)),
            };
            let code = self.given(arg, &taker);
            let text = if spread.is_empty() {
                code.text
            } else {
                format!("*{}", code.at(Level::Postfix))
            };
            texts.push((breaks_line_before(arg.syntax()), text));
        }
        let mut text = String::new();
        for (idx, (breaks, arg)) in texts.iter().enumerate() {
            if idx > 0 {
                text.push(',');
            }
            if *breaks {
                text.push_str(&self.broken());
            } else if idx > 0 {
                text.push(' ');
            }
            text.push_str(arg);
        }
        if text.is_empty() && !behind.is_empty() {
            return behind;
        }
        format!("({text}){behind}")
    }

    /// Whether a value is an array parameter that is `Array<out It>` in Kotlin.
    fn is_array_to_read(&self, value: &ast::Expr) -> bool {
        // So is its copy.
        if let ast::Expr::MethodCall(it) = bare(value) {
            let is_clone = it.name_ref().is_some_and(|it| it.text() == "clone");
            let receiver = it.receiver().filter(|_| is_clone);
            return receiver.is_some_and(|it| self.is_array_to_read(&it));
        }
        let Some(place) = self.facts.place_of(value) else {
            return false;
        };
        let Some(param) = self.facts.declaration(place).and_then(ast::Param::cast) else {
            return false;
        };
        let of_objects =
            matches!(self.type_of(value), Ty::Array(it) if !matches!(*it, Ty::Primitive(_)));
        of_objects && (param.is_varargs() || self.is_only_read(place))
    }

    /// An array that is one argument of `Object...`.
    fn is_one_of_many(&self, arg: &ast::Expr, declared: &Ty) -> bool {
        let (Ty::Array(given), Ty::Array(wanted)) = (self.type_of(arg), declared) else {
            return false;
        };
        matches!(*given, Ty::Primitive(_)) && !matches!(**wanted, Ty::Primitive(_))
    }

    /// Whether another method with the name takes a function in the same place.
    fn has_namesake(&self, method: MethodId, args: usize) -> bool {
        let Some(data) = hir::method_data(self.db, method) else {
            return false;
        };
        let count = |class: hir::ClassId| {
            hir::class_data(self.db, class).map_or(0, |it| {
                it.methods
                    .iter()
                    .filter(|it| {
                        it.name == data.name
                            && it.is_constructor == data.is_constructor
                            && (it.params.len() == args
                                || it.flags.contains(Modifiers::VARARGS)
                                    && it.params.len() <= args + 1)
                    })
                    .count()
            })
        };
        count(method.class) > 1
    }

    /// Java shows protected members to the whole package, Kotlin to subclasses alone.
    fn can_reach(&mut self, class: hir::ClassId, flags: Option<Modifiers>, at: &SyntaxNode) {
        let is_protected = flags.is_some_and(|it| it.visibility() == Visibility::Protected);
        if !is_protected || hir::class_source_file(self.db, class) == Some(self.file) {
            return;
        }
        let is_below = at.ancestors().any(|it| {
            let own = match ast::TypeDecl::cast(it.clone()) {
                Some(it) => self.facts.sema.class_of_decl(self.file, &it),
                None if it.kind() == SyntaxKind::CLASS_BODY => {
                    self.facts.sema.enclosing_class(self.file, &it)
                }
                None => None,
            };
            own.is_some_and(|it| hir::is_subclass_of(self.db, it, class))
        });
        if !is_below {
            let name = self.class_name(class, None);
            let what = format!(
                "this member of `{name}` is protected, and Kotlin shows it to subclasses only; make it public first"
            );
            self.fail(at, &what);
        }
    }

    fn method_call(&mut self, call: &ast::MethodCall) -> Code {
        let (Some(name), Some(list)) = (call.name_ref(), call.arg_list()) else {
            return self.fail(call.syntax(), "a call has no name");
        };
        let method = match self.facts.meaning(&name) {
            Some(Definition::Method(it)) => Some(*it),
            _ => None,
        };
        let args: Vec<ast::Expr> = list.args().collect();
        let text = name.text();
        let receiver = call.receiver();
        let is_super = matches!(receiver, Some(ast::Expr::SuperExpr(_)));
        let class = receiver.as_ref().and_then(|it| self.class_meant(it));
        let is_static = method
            .and_then(|it| hir::method_flags(self.db, it))
            .is_some_and(|it| it.is_static());

        if let Some(method) = method {
            let flags = hir::method_flags(self.db, method);
            self.can_reach(method.class, flags, call.syntax());
        }
        if let Some(code) = self.print(&receiver, &text, &args) {
            return code;
        }
        if is_static {
            if let Some(method) = method {
                if let Some(code) = self.static_call(method, &text, &args, &list) {
                    return code;
                }
            }
        }
        let owner = match (&receiver, class) {
            (Some(receiver), Some(class)) => {
                Some(self.static_owner(class, Some(receiver.syntax())))
            }
            (Some(ast::Expr::SuperExpr(it)), _) => Some(self.super_of(it)),
            (Some(_), None) if is_static => {
                method.map(|method| self.static_owner(method.class, None))
            }
            (Some(receiver), None) => Some(self.value(receiver).at(Level::Postfix)),
            (None, _) => match method {
                Some(method)
                    if is_static && !self.sees_constants_of(method.class, call.syntax()) =>
                {
                    Some(self.static_owner(method.class, None))
                }
                _ => None,
            },
        };
        let dot = call
            .syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .find(|it| it.kind() == SyntaxKind::DOT);
        let breaks = dot.is_some_and(|it| {
            it.prev_token()
                .is_some_and(|it| it.kind() == SyntaxKind::WHITESPACE && it.text().contains('\n'))
        });
        let dot = if breaks {
            format!("{}.", self.broken())
        } else {
            ".".to_owned()
        };
        let before = owner
            .as_ref()
            .map(|it| format!("{it}{dot}"))
            .unwrap_or_default();
        if !is_static {
            if let Some(method) = method {
                let code = self.member_call(
                    call,
                    method,
                    owner.as_deref(),
                    &before,
                    &args,
                    &list,
                    is_super,
                );
                if let Some(code) = code {
                    return code;
                }
            }
        }
        let of_annotation = method.filter(|_| args.is_empty()).filter(|it| {
            let header = hir::class_header(self.db, it.class);
            header.is_some_and(|it| it.kind == hir::ClassKind::Annotation)
                && hir::method_data(self.db, *it).is_some_and(|_| {
                    self.binary_name(it.class) != "java/lang/annotation/Annotation"
                })
        });
        if let Some(method) = of_annotation {
            let sig = hir::method_sig(self.db, method);
            let property = format!("{before}{}", library::escaped(&text));
            return Code::whole(match &sig.ret {
                Ty::Array(it) if self.is_class(it, "java/lang/Class") => {
                    format!("{property}.map {{ it.java }}.toTypedArray()")
                }
                it if self.is_class(it, "java/lang/Class") => format!("{property}.java"),
                _ => property,
            });
        }
        if let Some(property) = self
            .facts
            .place(&name)
            .and_then(|it| self.accessors.get(&it))
        {
            let property = property.clone();
            return match args.first() {
                None => Code::whole(format!("{before}{property}")),
                Some(value) => {
                    let ty = method.map(|it| hir::method_sig(self.db, it).params[0].clone());
                    let nullable = method
                        .and_then(|it| self.facts.parameters(it).first().copied())
                        .is_some_and(|it| self.facts.is_nullable(it));
                    let taker = Taker::new(ty.unwrap_or(Ty::Unknown), nullable);
                    let value = self.given(value, &taker).text;
                    Code::new(format!("{before}{property} = {value}"), Level::Lowest)
                }
            };
        }
        let mut types = self.type_arguments(call.type_arg_list());
        if types.is_empty() {
            types = method
                .and_then(|it| self.needed_type_arguments(call, it))
                .unwrap_or_default();
        }
        let arguments = self.arguments(&list, method);
        let name = library::escaped(&text);
        Code::whole(format!("{before}{name}{types}{arguments}"))
    }

    /// `Collections.emptySet<Any?>()`: neither the arguments nor the place of the call tell Kotlin
    /// the type.
    fn needed_type_arguments(&self, call: &ast::MethodCall, method: MethodId) -> Option<String> {
        let sig = hir::method_sig(self.db, method);
        if sig.n_type_params == 0 {
            return None;
        }
        let parent = call.syntax().parent()?;
        let is_receiver = match parent.kind() {
            SyntaxKind::METHOD_CALL | SyntaxKind::FIELD_ACCESS => true,
            SyntaxKind::ARG_LIST => false,
            _ => return None,
        };
        let params: Vec<Ty> = (0..sig.n_type_params)
            .map(|idx| {
                Ty::TypeParam(hir::TypeParamId {
                    owner: hir::GenericOwner::Method(method),
                    idx,
                })
            })
            .collect();
        let is_told = |param: &Ty| sig.params.iter().any(|it| mentions(it, param));
        if params.iter().all(is_told) {
            return None;
        }
        // A generic method around it may need this type to find its own.
        if !is_receiver {
            let outer = parent.parent().and_then(ast::MethodCall::cast);
            let outer = outer.and_then(|it| self.facts.called(it.syntax()));
            let is_plain = outer.is_none_or(|outer_id| {
                let list = ast::ArgList::cast(parent.clone());
                let at = list.and_then(|it| it.args().position(|it| it.syntax() == call.syntax()));
                let outer = hir::method_sig(self.db, outer_id);
                let last = outer.params.len().saturating_sub(1);
                let taken = outer.params.get(at.unwrap_or(0).min(last));
                taken.is_some_and(|it| {
                    let it = match it {
                        Ty::Array(element) if outer.varargs => element,
                        other => other,
                    };
                    let own = |idx| {
                        Ty::TypeParam(hir::TypeParamId {
                            owner: hir::GenericOwner::Method(outer_id),
                            idx,
                        })
                    };
                    self.is_class(it, "java/lang/Object")
                        || matches!(it, Ty::TypeParam(_))
                        || (0..outer.n_type_params).any(|idx| mentions(it, &own(idx)))
                })
            });
            if !is_plain {
                return None;
            }
        }
        let actual = self.type_of(&ast::Expr::MethodCall(call.clone()));
        let mut texts = Vec::new();
        for param in &params {
            let mut found = self.without_wildcard(&found_for(param, &sig.ret, &actual)?);
            if found == *param || found.is_unknown() {
                let Ty::TypeParam(id) = param else {
                    return None;
                };
                let bounds = hir::type_param_bounds(self.db, *id);
                let any = Ty::object(self.db, self.facts.platform);
                found = bounds.first().cloned().unwrap_or(any);
            }
            if params.iter().any(|it| mentions(&found, it)) {
                return None;
            }
            if found.contains_unknown() || matches!(found, Ty::Null | Ty::Primitive(_)) {
                return None;
            }
            let shape = Shape {
                nullable: self.is_class(&found, "java/lang/Object"),
                ..Shape::default()
            };
            texts.push(self.kotlin_type(&found, shape, None));
        }
        Some(format!("<{}>", texts.join(", ")))
    }

    fn super_of(&mut self, expr: &ast::SuperExpr) -> String {
        let Some(outer) = expr.qualifier() else {
            return "super".to_owned();
        };
        let is_interface = self
            .class_meant(&outer)
            .and_then(|it| hir::class_data(self.db, it))
            .is_some_and(|it| it.is_interface());
        let name = self.last_name(outer.syntax());
        if is_interface {
            format!("super<{name}>")
        } else {
            format!("super@{name}")
        }
    }

    /// `System.out.println(it)`
    fn print(
        &mut self,
        receiver: &Option<ast::Expr>,
        name: &str,
        args: &[ast::Expr],
    ) -> Option<Code> {
        let receiver = receiver.as_ref()?;
        if !matches!(name, "println" | "print") || receiver.syntax().text() != "System.out" {
            return None;
        }
        // An own `println()` would be taken instead.
        let has_own = self.within.iter().any(|class| {
            let above = hir::all_supers(self.db, *class);
            let mut all = std::iter::once(*class).chain(above.iter().copied());
            all.any(|it| !hir::methods_named(self.db, it, name).is_empty())
        });
        if has_own {
            return None;
        }
        match args {
            [] => Some(Code::whole(format!("{name}()"))),
            [value] if !matches!(self.type_of(value), Ty::Array(_)) => {
                let value = self.expr(value).text;
                Some(Code::whole(format!("{name}({value})")))
            }
            _ => None,
        }
    }

    /// Static methods that Kotlin has another way for.
    fn static_call(
        &mut self,
        method: MethodId,
        name: &str,
        args: &[ast::Expr],
        list: &ast::ArgList,
    ) -> Option<Code> {
        let class = self.binary_name(method.class);
        match (class.as_str(), name, args) {
            ("java/lang/String", "valueOf", [value]) => {
                if matches!(self.type_of(value), Ty::Array(_)) {
                    let value = self.value(value).text;
                    return Some(Code::whole(format!("String({value})")));
                }
                Some(self.expr(value).call("toString"))
            }
            ("java/lang/String", "format", _) => {
                let arguments = self.arguments(list, Some(method));
                Some(Code::whole(format!("String.format{arguments}")))
            }
            ("java/util/Optional", "ofNullable", [value])
                if self.facts.is_unbounded(&self.type_of(value)) =>
            {
                // Kotlin has `T & Any` in it.
                let ty = self.kotlin_type(&self.type_of(value), Shape::default(), None);
                let value = self.expr(value).text;
                Some(Code::new(
                    format!("Optional.ofNullable({value}) as Optional<{ty}>"),
                    Level::As,
                ))
            }
            ("java/util/Objects", "requireNonNull", [value]) => Some(self.value(value).not_null()),
            ("java/util/Objects", "requireNonNull", [value, _])
                if self.facts.can_be_null(value) =>
            {
                let arguments = self.arguments(list, Some(method));
                let owner = self.static_owner(method.class, None);
                Some(Code::whole(format!("{owner}.requireNonNull{arguments}")).not_null())
            }
            ("java/util/Arrays", "copyOf", [array, size]) => {
                let place = self.facts.place_of(array)?;
                if !self.facts.has_null_elements(place) {
                    return None;
                }
                let array = self.value(array).at(Level::Postfix);
                let size = self.number(size, PrimitiveType::Int).text;
                Some(Code::whole(format!("{array}.copyOf({size})")))
            }
            (_, "valueOf", [value]) => {
                let boxed = PrimitiveType::from_boxed_class(&class)?;
                (self.type_of(value) == Ty::Primitive(boxed)).then(|| self.expr(value))
            }
            _ => None,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn member_call(
        &mut self,
        call: &ast::MethodCall,
        method: MethodId,
        owner: Option<&str>,
        before: &str,
        args: &[ast::Expr],
        list: &ast::ArgList,
        is_super: bool,
    ) -> Option<Code> {
        let data = hir::method_data(self.db, method)?;
        let name = data.name.as_str();
        let classes = library::declaring_classes(self.db, method);
        let is_statement = call
            .syntax()
            .parent()
            .is_some_and(|it| it.kind() == SyntaxKind::EXPR_STMT);
        let of_object = classes.iter().any(|it| it == "java/lang/Object");
        if of_object && name == "equals" && args.len() == 1 && !is_super && owner.is_some() {
            let receiver = call.receiver()?;
            let lhs = self.expr(&receiver).at(Level::Equality);
            let rhs = self.expr(&args[0]).at(Level::Comparison);
            return Some(Code::new(format!("{lhs} == {rhs}"), Level::Equality));
        }
        let sig = hir::method_sig(self.db, method);
        let takes_int = sig.params.first() == Some(&Ty::INT);
        // `builder.length()` and `builder.charAt(0)` as well: the classes implement `CharSequence`.
        let found = classes
            .iter()
            .find_map(|it| library::member(it, name, args.len(), takes_int));
        if let Some(found) = found {
            let owner = owner.unwrap_or("this");
            return Some(match found {
                Member::Property(it) => Code::whole(if before.is_empty() {
                    it.to_owned()
                } else {
                    format!("{before}{it}")
                }),
                Member::Function(it) => {
                    let arguments = self.arguments(list, Some(method));
                    Code::whole(format!("{before}{it}{arguments}"))
                }
                Member::Index => {
                    let place = Taker::new(
                        sig.params[0].clone(),
                        matches!(sig.params[0], Ty::TypeParam(_)),
                    );
                    let index = self.given(&args[0], &place).text;
                    if is_super {
                        let name = if name == "charAt" { "get" } else { name };
                        Code::whole(format!("super.{name}({index})"))
                    } else {
                        Code::whole(format!("{owner}[{index}]"))
                    }
                }
                Member::Itself => Code::whole(owner.to_owned()),
                Member::OfObject => {
                    let arguments = self.arguments(list, Some(method));
                    Code::whole(format!("({owner} as java.lang.Object).{name}{arguments}"))
                }
            });
        }
        if let Some(code) = self.any_element(call, name, owner, args, &classes, is_super) {
            return Some(code);
        }
        if name == "toArray"
            && classes.iter().any(|it| it == "java/util/Collection")
            && args.len() < 2
        {
            return Some(Code::whole(format!("{before}toTypedArray()")));
        }
        if name == "sort" && classes.iter().any(|it| it == "java/util/List") && args.len() == 1 {
            if is_null(&args[0]) {
                return Some(self.fail(call.syntax(), "`sort(null)` has no counterpart in Kotlin"));
            }
            let comparator = self.arguments(list, Some(method));
            return Some(Code::whole(format!("{before}sortWith{comparator}")));
        }
        if is_statement && args.len() == 2 && owner.is_some() && !is_super {
            let is_put = name == "put" && classes.iter().any(|it| it == "java/util/Map")
                || name == "set" && classes.iter().any(|it| it == "java/util/List");
            if is_put {
                let key = self.given(&args[0], &Taker::new(Ty::Unknown, false)).text;
                let of_nulls = call
                    .receiver()
                    .and_then(|it| self.facts.place_of(&it))
                    .is_some_and(|it| self.facts.has_null_elements(it));
                let value = self
                    .given(&args[1], &Taker::new(sig.params[1].clone(), of_nulls))
                    .text;
                let owner = owner?;
                return Some(Code::new(
                    format!("{owner}[{key}] = {value}"),
                    Level::Lowest,
                ));
            }
        }
        if classes.first().is_some_and(|it| it == "java/lang/String") {
            return Some(self.string_call(name, owner?, before, args, list, method));
        }
        None
    }

    /// `list.contains(it)` with an `it` of any type, which Kotlin doesn't let pass.
    fn any_element(
        &mut self,
        call: &ast::MethodCall,
        name: &str,
        owner: Option<&str>,
        args: &[ast::Expr],
        classes: &[syntax::SmolStr],
        is_super: bool,
    ) -> Option<Code> {
        let [arg] = args else { return None };
        let of = |binary: &str| classes.iter().any(|it| it == binary);
        let (binary, idx, kind) = match name {
            "contains" | "remove" if of("java/util/Collection") => {
                ("java/util/Collection", 0, "MutableCollection<Any?>")
            }
            "indexOf" | "lastIndexOf" if of("java/util/List") => {
                ("java/util/List", 0, "MutableList<Any?>")
            }
            "get" | "remove" | "containsKey" if of("java/util/Map") => {
                ("java/util/Map", 0, "MutableMap<Any?, *>")
            }
            _ => return None,
        };
        let given = self.type_of(arg);
        let receiver = match call.receiver().filter(|_| !is_super) {
            Some(it) => self.type_of(&it),
            None => hir::this_ty(
                self.db,
                self.facts.sema.enclosing_class(self.file, call.syntax())?,
            ),
        };
        let platform = self.facts.platform;
        let class = hir::lookup_class(self.db, platform, binary)?;
        let Ty::Class(_, elements) = hir::find_super(self.db, platform, &receiver, class)? else {
            return None;
        };
        let element = self.without_wildcard(elements.get(idx)?);
        let is_known = |it: &Ty| !matches!(it, Ty::Unknown | Ty::Null | Ty::Primitive(_));
        if !is_known(&given)
            || !is_known(&element)
            || hir::is_assignable(self.db, platform, &given, &element)
            || hir::is_assignable(self.db, platform, &element, &given)
                && !matches!(&given, Ty::Class(class, _)
                    if self.binary_name(*class) == "java/lang/Object")
        {
            return None;
        }
        if is_super {
            return Some(self.fail(
                call.syntax(),
                "Kotlin doesn't let a value of any type be looked for in this collection",
            ));
        }
        let kind = if binary == "java/util/Map" {
            let value = self.kotlin_type(elements.get(1)?, Shape::default(), None);
            kind.replace('*', &value)
        } else {
            kind.to_owned()
        };
        let value = self.expr(arg).text;
        Some(Code::whole(format!(
            "({} as {kind}).{name}({value})",
            owner.unwrap_or("this")
        )))
    }

    fn string_call(
        &mut self,
        name: &str,
        owner: &str,
        before: &str,
        args: &[ast::Expr],
        list: &ast::ArgList,
        method: MethodId,
    ) -> Code {
        let mut texts: Vec<String> = Vec::new();
        let sig = hir::method_sig(self.db, method);
        for (arg, ty) in args.iter().zip(&sig.params) {
            let of_char =
                matches!(name, "indexOf" | "lastIndexOf") && texts.is_empty() && *ty == Ty::INT;
            let ty = if of_char {
                Ty::Primitive(PrimitiveType::Char)
            } else {
                ty.clone()
            };
            texts.push(self.given(arg, &Taker::new(ty, false)).text);
        }
        let first = texts.first().cloned().unwrap_or_default();
        let of_string =
            |this: &Self, idx: usize| sig.params.get(idx).is_some_and(|it| this.is_string(it));
        match (name, args.len()) {
            ("equalsIgnoreCase", 1) => {
                Code::whole(format!("{before}equals({first}, ignoreCase = true)"))
            }
            ("compareToIgnoreCase", 1) => {
                Code::whole(format!("{before}compareTo({first}, ignoreCase = true)"))
            }
            ("toLowerCase", _) | ("toUpperCase", _) => {
                let name = if name == "toLowerCase" {
                    "lowercase"
                } else {
                    "uppercase"
                };
                let locale = if first.is_empty() {
                    "java.util.Locale.getDefault()".to_owned()
                } else {
                    first
                };
                Code::whole(format!("{before}{name}({locale})"))
            }
            ("getBytes", 0) => Code::whole(format!("{before}toByteArray()")),
            ("getBytes", 1) if of_string(self, 0) => {
                Code::whole(format!("{before}toByteArray(charset({first}))"))
            }
            ("getBytes", 1) => Code::whole(format!("{before}toByteArray({first})")),
            ("concat", 1) => Code::new(format!("{owner} + {first}"), Level::Sum),
            ("trim", 0) => Code::whole(format!("{before}trim {{ it <= ' ' }}")),
            ("matches", 1) => Code::whole(format!("{before}matches({first}.toRegex())")),
            ("replaceAll", 2) => {
                Code::whole(format!("{before}replace({first}.toRegex(), {})", texts[1]))
            }
            ("replaceFirst", 2) => Code::whole(format!(
                "{before}replaceFirst({first}.toRegex(), {})",
                texts[1]
            )),
            ("split", 1) => Code::whole(format!(
                "{before}split({first}.toRegex()).dropLastWhile {{ it.isEmpty() }}.toTypedArray()"
            )),
            ("replace", 2)
                if matches!(sig.params[0], Ty::Primitive(_)) || self.gives_strings(args) =>
            {
                Code::whole(format!("{before}replace({first}, {})", texts[1]))
            }
            ("replace", 2) => Code::whole(format!(
                "{before}replace({first}.toString(), {}.toString())",
                texts[1]
            )),
            _ if library::is_in_kotlin_string(name, args.len()) => {
                Code::whole(format!("{before}{name}({})", texts.join(", ")))
            }
            _ => {
                let arguments = self.arguments(list, Some(method));
                Code::whole(format!("({owner} as java.lang.String).{name}{arguments}"))
            }
        }
    }

    fn gives_strings(&self, args: &[ast::Expr]) -> bool {
        args.iter().all(|it| self.is_string(&self.type_of(it)))
    }

    fn new_object(&mut self, expr: &ast::NewExpr) -> Code {
        let (Some(ty), Some(list)) = (expr.ty(), expr.arg_list()) else {
            return self.fail(expr.syntax(), "`new` has no type");
        };
        let target = self.facts.called(expr.syntax());
        let whole = ast::Expr::NewExpr(expr.clone());
        let resolved = self.facts.sema.resolve_type(self.file, &ty);
        let binary = resolved.as_class().map(|it| self.binary_name(it));
        let args: Vec<ast::Expr> = list.args().collect();
        if expr.body().is_none() {
            match (binary.as_deref(), args.as_slice()) {
                (Some("java/lang/Object"), _) => return Code::whole("Any()"),
                (Some("java/lang/String"), []) => return Code::whole("\"\""),
                (Some("java/lang/String"), [value]) if self.is_string(&self.type_of(value)) => {
                    let value = self.value(value).at(Level::Postfix);
                    return Code::whole(format!("String({value}.toCharArray())"));
                }
                (Some("java/lang/String"), [bytes, charset])
                    if self.is_string(&self.type_of(charset)) =>
                {
                    let bytes = self.value(bytes).text;
                    let charset = self.value(charset).text;
                    return Code::whole(format!("String({bytes}, charset({charset}))"));
                }
                (Some(boxed), [value]) if PrimitiveType::from_boxed_class(boxed).is_some() => {
                    let own = PrimitiveType::from_boxed_class(boxed);
                    if self.unboxed(&self.type_of(value)) == own {
                        return self.value(value);
                    }
                    return self.fail(expr.syntax(), "a boxed number is made from a text");
                }
                _ => {}
            }
        }
        let is_diamond = ty
            .syntax()
            .children()
            .find_map(ast::TypeArgList::cast)
            .is_some_and(|it| it.args().next().is_none());
        let actual = self.type_of(&whole);
        let name = match &resolved {
            Ty::Class(class, _) => match library::kotlin_class(&self.binary_name(*class)) {
                Some(it) => it.replace("Mutable", ""),
                None => self.class_name(*class, Some(&ty)),
            },
            _ => self
                .plain_type(&ty)
                .split('<')
                .next()
                .unwrap_or_default()
                .to_owned(),
        };
        let is_raw = matches!(&resolved, Ty::Class(class, args) if args.is_empty() && !is_diamond
            && hir::class_data(self.db, *class).is_some_and(|it| !it.type_params.is_empty()));
        let types = if is_diamond {
            let is_expected = expr.syntax().parent().is_some_and(|it| {
                matches!(
                    it.kind(),
                    SyntaxKind::VARIABLE_DECLARATOR
                        | SyntaxKind::ASSIGN_EXPR
                        | SyntaxKind::RETURN_STMT
                )
            });
            // In a lambda Java finds the type from outside, and what is known here says nothing.
            let says_nothing = expr
                .syntax()
                .parent()
                .is_some_and(|it| it.kind() == SyntaxKind::LAMBDA_EXPR)
                && matches!(&actual, Ty::Class(_, args)
                    if args.iter().any(|it| self.is_class(it, "java/lang/Object")));
            let is_expected = is_expected || says_nothing;
            if is_expected && expr.body().is_none() && !self.is_inferred_local(expr.syntax()) {
                String::new()
            } else {
                self.arguments_of(&actual)
            }
        } else if is_raw {
            let is_told = expr.syntax().parent().is_some_and(|it| {
                matches!(
                    it.kind(),
                    SyntaxKind::VARIABLE_DECLARATOR
                        | SyntaxKind::ASSIGN_EXPR
                        | SyntaxKind::RETURN_STMT
                        | SyntaxKind::ARG_LIST
                )
            });
            if is_told && !args.is_empty() {
                String::new()
            } else {
                self.arguments_of(&resolved)
            }
        } else if self
            .array_taker(expr.syntax())
            .is_some_and(|it| self.facts.has_null_elements(it))
        {
            String::new()
        } else {
            let inner = ty.syntax().children().find_map(ast::TypeArgList::cast);
            self.type_arguments(inner)
        };
        let outer = expr
            .qualifier()
            .map(|it| format!("{}.", self.value(&it).at(Level::Postfix)))
            .unwrap_or_default();
        let is_interface = resolved
            .as_class()
            .and_then(|it| hir::class_data(self.db, it))
            .is_some_and(|it| it.is_interface());
        let Some(body) = expr.body() else {
            let arguments = self.arguments(&list, target);
            return Code::whole(format!("{outer}{name}{types}{arguments}"));
        };
        let arguments = if is_interface {
            String::new()
        } else {
            self.arguments(&list, target)
        };
        let body = self.object_body(&body);
        Code::whole(format!("object : {outer}{name}{types}{arguments} {body}"))
    }

    /// `var list = new ArrayList<>()`: the variable says nothing about the type.
    fn is_inferred_local(&self, node: &SyntaxNode) -> bool {
        let holder = node
            .parent()
            .filter(|it| it.kind() == SyntaxKind::VARIABLE_DECLARATOR)
            .and_then(|it| it.parent());
        let ty = holder.and_then(|it| it.children().find_map(ast::Type::cast));
        ty.is_some_and(|it| it.syntax().text() == "var")
    }

    /// A type without the type parameters of other methods and classes.
    fn with_own_params(&self, ty: &Ty, at: &SyntaxNode) -> Ty {
        match ty {
            Ty::TypeParam(param) => {
                let is_own = at.ancestors().any(|it| match param.owner {
                    hir::GenericOwner::Class(class) => ast::TypeDecl::cast(it)
                        .and_then(|it| self.facts.sema.class_of_decl(self.file, &it))
                        .is_some_and(|it| it == class),
                    hir::GenericOwner::Method(method) => {
                        let name = it.children().find_map(ast::Name::cast);
                        let found =
                            name.and_then(|it| self.facts.sema.classify_name(self.file, &it));
                        matches!(found, Some(Definition::Method(it)) if it == method)
                    }
                });
                if is_own {
                    ty.clone()
                } else {
                    Ty::Unknown
                }
            }
            Ty::Class(class, args) => {
                let args = args.iter().map(|it| self.with_own_params(it, at));
                Ty::Class(*class, args.collect())
            }
            Ty::Array(it) => Ty::array(self.with_own_params(it, at)),
            Ty::Wildcard(hir::Wildcard::Extends(it)) => Ty::Wildcard(hir::Wildcard::Extends(
                Box::new(self.with_own_params(it, at)).into(),
            )),
            other => other.clone(),
        }
    }

    fn arguments_of(&self, ty: &Ty) -> String {
        let text = match ty {
            Ty::Class(class, args) => {
                let own = hir::class_data(self.db, *class).map_or(0, |it| it.type_params.len());
                let args: Vec<String> = args
                    .iter()
                    .take(own)
                    .map(|it| {
                        let it = self.without_wildcard(it);
                        self.kotlin_type(&it, Shape::default(), None)
                    })
                    .collect();
                if args.is_empty() {
                    vec!["Any?"; own].join(", ")
                } else {
                    args.join(", ")
                }
            }
            _ => String::new(),
        };
        if text.is_empty() {
            text
        } else {
            format!("<{text}>")
        }
    }

    pub(super) fn without_wildcard(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Wildcard(hir::Wildcard::Extends(it) | hir::Wildcard::Super(it)) => (**it).clone(),
            Ty::Wildcard(hir::Wildcard::Capture {
                lower: Some(it), ..
            }) => (**it).clone(),
            Ty::Wildcard(hir::Wildcard::Capture { upper, .. }) => (**upper).clone(),
            Ty::Wildcard(hir::Wildcard::Unbounded) => Ty::object(self.db, self.facts.platform),
            other => other.clone(),
        }
    }

    // Lambdas.

    /// A lambda or a method reference. As an argument it needs no type in front.
    fn function_value(&mut self, expr: &ast::Expr, ty: &Ty, is_argument: bool) -> Code {
        let Some(method) = hir::functional_method(self.db, self.facts.platform, ty) else {
            return self.fail(expr.syntax(), "the type of this lambda isn't known");
        };
        let sig = hir::method_sig(self.db, method.id);
        let of = |it: &Ty| self.without_wildcard(&self.without_wildcard(it).subst(&method.subst));
        let params: Vec<Ty> = sig.params.iter().map(of).collect();
        let result = of(&sig.ret);
        let body = match expr {
            ast::Expr::LambdaExpr(it) => self.lambda(it, &result),
            ast::Expr::MethodRef(it) => self.method_reference(it, &params, &result),
            _ => return self.fail(expr.syntax(), "this is no lambda"),
        };
        if is_argument {
            return Code::whole(body);
        }
        let Ty::Class(class, _) = ty else {
            return Code::whole(body);
        };
        let binary = self.binary_name(*class);
        let name = match library::kotlin_class(&binary) {
            Some(_) => return self.fail(expr.syntax(), "Kotlin has no lambda for this type"),
            None => self.class_name(*class, None),
        };
        let types = self.arguments_of(&self.with_own_params(ty, expr.syntax()));
        Code::whole(if body.starts_with('{') {
            format!("{name}{types} {body}")
        } else {
            format!("{name}{types}({body})")
        })
    }

    fn lambda(&mut self, lambda: &ast::LambdaExpr, result: &Ty) -> String {
        self.scopes.push(Default::default());
        let params: Vec<ast::Name> = lambda
            .param_list()
            .into_iter()
            .flat_map(|it| it.params())
            .filter_map(|it| it.name())
            .collect();
        let mut names: Vec<String> = Vec::new();
        for name in &params {
            let is_unnamed = name.text() == "_";
            names.push(if is_unnamed {
                "_".to_owned()
            } else {
                self.declare_name(name)
            });
        }
        let head = if names.is_empty() {
            String::new()
        } else {
            format!("{} ->", names.join(", "))
        };
        self.targets.push(Target::Lambda {
            result: result.clone(),
            labelled: false,
        });
        self.before.push(Vec::new());
        let jumps = std::mem::take(&mut self.jumps);
        let text = if let Some(value) = lambda.body_expr() {
            self.indent += 1;
            let value = if *result == Ty::Void {
                self.expression_statement(&value)
            } else {
                let nullable = !matches!(result, Ty::Primitive(_));
                self.given(&value, &Taker::new(result.clone(), nullable))
                    .text
            };
            self.indent -= 1;
            let before = self.before.last().cloned().unwrap_or_default();
            if before.is_empty() && !value.contains('\n') {
                let gap = if head.is_empty() { "" } else { " " };
                format!("{{ {head}{gap}{value} }}")
            } else {
                self.braced(&head, |this| {
                    for line in &before {
                        this.line(line);
                    }
                    this.line(&value);
                })
            }
        } else if let Some(block) = lambda.body_block() {
            let reassigned: Vec<ast::Name> = params
                .iter()
                .filter(|it| self.facts.is_written(it.syntax().text_range()))
                .cloned()
                .collect();
            self.braced(&head, |this| {
                for name in &reassigned {
                    let name = library::escaped(&name.text());
                    this.line(&format!("var {name} = {name}"));
                }
                this.block_inside(&block);
            })
        } else {
            "{}".to_owned()
        };
        self.jumps = jumps;
        self.before.pop();
        self.scopes.pop();
        match self.targets.pop() {
            Some(Target::Lambda { labelled: true, .. }) => format!("lambda@{text}"),
            _ => text,
        }
    }

    /// `{ a ->` and lines.
    fn braced(&mut self, head: &str, write: impl FnOnce(&mut Self)) -> String {
        let body = self.braces(write);
        if head.is_empty() {
            return body;
        }
        match body.strip_prefix('{') {
            Some("}") => format!("{{ {head} }}"),
            Some(rest) => format!("{{ {head}{rest}"),
            None => body,
        }
    }

    fn method_reference(&mut self, expr: &ast::MethodRef, params: &[Ty], result: &Ty) -> String {
        const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
        let names: Vec<&str> = match params.len() {
            1 => vec!["it"],
            count => NAMES.iter().copied().take(count).collect(),
        };
        let head = if names.len() > 1 {
            format!("{} -> ", names.join(", "))
        } else {
            String::new()
        };
        let resolution = expr
            .name_ref()
            .and_then(|it| self.facts.meaning(&it).cloned());
        let method = match resolution {
            Some(Definition::Method(it)) => Some(it),
            _ => None,
        };
        if expr.is_constructor() {
            let ty = match (expr.receiver_type(), expr.receiver_expr()) {
                (Some(ty), _) => self.facts.sema.resolve_type(self.file, &ty),
                (None, Some(it)) => match self.class_meant(&it) {
                    Some(class) => Ty::class(class),
                    None => return self.fail(expr.syntax(), "this class isn't known").text,
                },
                _ => return self.fail(expr.syntax(), "this class isn't known").text,
            };
            if let Ty::Array(element) = &ty {
                let made = match &**element {
                    Ty::Primitive(it) => format!("{}Array(it)", primitive(*it)),
                    element => {
                        let element = self.kotlin_type(element, Shape::default(), None);
                        format!("arrayOfNulls<{element}>(it)")
                    }
                };
                return format!("{{ {made} }}");
            }
            let name = match ty.as_class() {
                Some(class) => self.class_name(class, expr.receiver_type().as_ref()),
                None => return self.fail(expr.syntax(), "this class isn't known").text,
            };
            // `Object` is also what stays when Java finds the type only from outside.
            let says_nothing = matches!(result, Ty::Class(_, args)
                if args.iter().any(|it| self.is_class(it, "java/lang/Object")));
            let is_told = *result != Ty::Void && result.as_class() == ty.as_class();
            let of_result = if is_told && !says_nothing {
                self.arguments_of(result)
            } else {
                String::new()
            };
            return format!("{{ {head}{name}{of_result}({}) }}", names.join(", "));
        }
        let Some(name) = expr.name_ref() else {
            return self
                .fail(expr.syntax(), "a method reference has no name")
                .text;
        };
        let Some(method) = method else {
            return self.fail(expr.syntax(), "this method isn't known").text;
        };
        let sig = hir::method_sig(self.db, method);
        let is_static = hir::method_flags(self.db, method).is_some_and(|it| it.is_static());
        let class = expr
            .receiver_expr()
            .and_then(|it| self.class_meant(&it))
            .or_else(|| {
                let ty = expr.receiver_type()?;
                self.facts.sema.resolve_type(self.file, &ty).as_class()
            });
        // Kotlin converts no numbers on their own.
        let arg = |this: &Self, idx: usize, to: Option<&Ty>| {
            let name = names.get(idx).copied().unwrap_or("it");
            let from = params.get(idx).and_then(|it| this.unboxed(it));
            match (from, to.and_then(|it| this.unboxed(it))) {
                (Some(from), Some(to)) => this.converted(Code::whole(name), from, to).text,
                _ => name.to_owned(),
            }
        };
        let accessor = self
            .facts
            .method_place(method)
            .and_then(|it| self.accessors.get(&it).cloned());
        let (owner, first) = match (class, expr.receiver_expr()) {
            (Some(class), written) if is_static => {
                let written = written.as_ref().map(|it| it.syntax().clone());
                (self.static_owner(class, written.as_ref()), 0)
            }
            (Some(_), _) => (names.first().copied().unwrap_or("it").to_owned(), 1),
            (None, Some(receiver)) => {
                if !is_pure(&receiver) && receiver.syntax().text() != "System.out" {
                    let receiver = self.value(&receiver).at(Level::Postfix);
                    return format!("{receiver}::{}", library::escaped(&name.text()));
                }
                (self.value(&receiver).at(Level::Postfix), 0)
            }
            (None, None) => return self.fail(expr.syntax(), "this method isn't known").text,
        };
        let args: Vec<String> = (first..names.len())
            .map(|idx| arg(self, idx, sig.params.get(idx - first)))
            .collect();
        let text = name.text();
        let classes = library::declaring_classes(self.db, method);
        let takes_int = sig.params.first() == Some(&Ty::INT);
        let found = classes
            .iter()
            .find_map(|it| library::member(it, &text, args.len(), takes_int));
        let is_text = classes.first().is_some_and(|it| it == "java/lang/String");
        let class = self.binary_name(method.class);
        let call = match found {
            _ if is_static && class == "java/lang/String" && text == "valueOf" => {
                format!("{}.toString()", args.join(", "))
            }
            Some(_) if is_static => format!("{owner}.{text}({})", args.join(", ")),
            Some(Member::Property(it)) => format!("{owner}.{it}"),
            Some(Member::Function(it)) => format!("{owner}.{it}({})", args.join(", ")),
            Some(Member::Index) => format!("{owner}[{}]", args.join(", ")),
            Some(Member::Itself) => owner,
            Some(Member::OfObject) => {
                format!("({owner} as java.lang.Object).{text}({})", args.join(", "))
            }
            None if accessor.is_some() => match (accessor, args.first()) {
                (Some(property), None) => format!("{owner}.{property}"),
                (Some(property), Some(value)) => format!("{owner}.{property} = {value}"),
                (None, _) => String::new(),
            },
            None if text == "equals" && args.len() == 1 => format!("{owner} == {}", args[0]),
            None if is_text && !is_static => match (text.as_str(), args.len()) {
                ("trim", 0) => format!("{owner}.trim {{ c -> c <= ' ' }}"),
                ("toLowerCase", 0) => format!("{owner}.lowercase(java.util.Locale.getDefault())"),
                ("toUpperCase", 0) => format!("{owner}.uppercase(java.util.Locale.getDefault())"),
                ("equalsIgnoreCase", 1) => {
                    format!("{owner}.equals({}, ignoreCase = true)", args[0])
                }
                ("getBytes", 0) => format!("{owner}.toByteArray()"),
                ("concat", 1) => format!("{owner} + {}", args[0]),
                _ if library::is_in_kotlin_string(&text, args.len()) => {
                    format!("{owner}.{text}({})", args.join(", "))
                }
                _ => format!("({owner} as java.lang.String).{text}({})", args.join(", ")),
            },
            None => {
                let name = library::escaped(&text);
                let owner = if owner == "super" && first == 0 {
                    "super".to_owned()
                } else {
                    owner
                };
                format!("{owner}.{name}({})", args.join(", "))
            }
        };
        let value = match (self.unboxed(&sig.ret), self.unboxed(result)) {
            (Some(from), Some(to)) if from != to => {
                self.converted(Code::whole(call), from, to).text
            }
            _ => call,
        };
        format!("{{ {head}{value} }}")
    }
}

/// The type that two numbers are counted with.
pub(super) fn common_number(one: PrimitiveType, other: PrimitiveType) -> PrimitiveType {
    use PrimitiveType::*;
    for wide in [Double, Float, Long] {
        if one == wide || other == wide {
            return wide;
        }
    }
    if one == Boolean {
        Boolean
    } else {
        Int
    }
}
