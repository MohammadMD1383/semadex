//! semadex: `count = 1`, `it.count += 2` and `values[0]++` in a text to evaluate change the program.

use anyhow::{bail, Context};
use base_db::tr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind,
};

use crate::{
    compiled::needs_compiler,
    eval,
    evaluator::{field_in_scope, field_value, incomplete, null_pointer, operand, Cx, Val},
    fragment::{check_unboxing, compound_operator, is_constant},
    jdwp::{signature_to_type_name, FieldInfo, Value},
    session::Session,
    variables::find_field,
};

/// Where a value is kept.
enum Place {
    Local {
        slot: i32,
        signature: String,
    },
    Field {
        declaring: u64,
        field: FieldInfo,
        object: u64,
    },
    Element {
        array: u64,
        index: i32,
        signature: String,
    },
}

impl Place {
    fn signature(&self) -> &str {
        match self {
            Place::Local { signature, .. } | Place::Element { signature, .. } => signature,
            Place::Field { field, .. } => &field.signature,
        }
    }
}

pub(crate) fn can_be_assigned(target: &ast::Expr) -> bool {
    match target {
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|inner| can_be_assigned(&inner)),
        ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_) | ast::Expr::ArrayAccess(_) => true,
        _ => false,
    }
}

impl Session {
    pub(crate) fn assign_in_program(
        &mut self,
        cx: &mut Cx,
        target: &ast::Expr,
        op: SyntaxKind,
        value: &ast::Expr,
    ) -> anyhow::Result<Val> {
        let place = self.place_of(cx, target)?;
        let Some(op) = compound_operator(op) else {
            let given = self.eval_value(cx, value)?;
            // `(byte) 1` isn't needed for a number that fits.
            let is_literal = is_constant(cx, value) || is_number(value);
            return self.put(cx, &place, given, is_literal);
        };
        let before = self.read_place(cx, &place)?;
        check_unboxing(&before, target)?;
        let is_primitive = self.primitive(cx, &before)?.is_some();
        // A text is made of the left side before the right one is computed.
        let text = match &before {
            Val::Jdwp(value, _) if op == SyntaxKind::PLUS && !is_primitive && !value.is_null() => {
                Some(Val::Str(self.string_of(cx, &before)?))
            }
            _ => None,
        };
        let right = self.eval_value(cx, value)?;
        if is_primitive {
            check_unboxing(&right, value)?;
        }
        let left = text
            .as_ref()
            .filter(|_| self.is_string(&before) || self.is_string(&right))
            .unwrap_or(&before);
        let result = self.binary_values(cx, op, left, &right, target, value)?;
        self.put_computed(cx, &place, &before, result)
    }

    pub(crate) fn increment_in_program(
        &mut self,
        cx: &mut Cx,
        target: &ast::Expr,
        op: SyntaxKind,
        postfix: bool,
    ) -> anyhow::Result<Val> {
        let place = self.place_of(cx, target)?;
        let before = self.read_place(cx, &place)?;
        check_unboxing(&before, target)?;
        let (op, sign) = match op {
            SyntaxKind::PLUS_PLUS => (SyntaxKind::PLUS, "++"),
            _ => (SyntaxKind::MINUS, "--"),
        };
        let after = self
            .primitive(cx, &before)?
            .and_then(|value| eval::binary(op, value, Value::Int(1)).ok())
            .with_context(|| {
                let target = target.syntax().text();
                tr!(
                    "运算符 `{sign}` 不能用在 `{target}` 上",
                    "Operator `{sign}` cannot be applied to `{target}`"
                )
            })?;
        let after = self.put_computed(cx, &place, &before, Val::Jdwp(after, None))?;
        Ok(if postfix { before } else { after })
    }

    /// `task = () -> 1`: the value needs a compiler, the assignment doesn't.
    pub(crate) fn assign_compiled(
        &mut self,
        cx: &mut Cx,
        text: &str,
    ) -> anyhow::Result<Option<Val>> {
        let Ok(ast::Expr::AssignExpr(assignment)) = eval::parse(text) else {
            return Ok(None);
        };
        let is_plain = assignment
            .op_token()
            .is_some_and(|op| op.kind() == SyntaxKind::EQ);
        let (Some(target), Some(value)) = (assignment.lhs(), assignment.rhs()) else {
            return Ok(None);
        };
        let target_text = target.syntax().text().to_string();
        if !cx.assigns || !is_plain || !can_be_assigned(&target) || needs_compiler(&target_text) {
            return Ok(None);
        }
        let place = self.place_of(cx, &target)?;
        let mut code = value.syntax().text().to_string();
        if matches!(
            value,
            ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) | ast::Expr::ParenExpr(_)
        ) {
            let wanted = signature_to_type_name(place.signature()).replace('$', ".");
            code = format!("({wanted}) ({code})");
        }
        let given = self.eval_compiled(cx, &code)?;
        self.put(cx, &place, given, false).map(Some)
    }

    fn place_of(&mut self, cx: &mut Cx, target: &ast::Expr) -> anyhow::Result<Place> {
        let vm = cx.vm.clone();
        match target {
            ast::Expr::ParenExpr(paren) => self.place_of(cx, &operand(paren.expr())?),
            ast::Expr::NameExpr(expr) => {
                let name = expr.name_ref().context(incomplete())?.text();
                let vars = self.visible_locals(&vm, &cx.frame)?.unwrap_or_default();
                if let Some(var) = vars.into_iter().rev().find(|var| var.name == *name) {
                    return Ok(Place::Local {
                        slot: var.slot,
                        signature: var.signature,
                    });
                }
                match field_in_scope(&vm, &cx.frame, &name)? {
                    Some((declaring, field, object)) => Ok(Place::Field {
                        declaring,
                        field,
                        object,
                    }),
                    None => bail!("There is no variable `{name}` here"),
                }
            }
            ast::Expr::FieldAccess(access) => {
                let name = access.name_ref().context(incomplete())?.text();
                let receiver = operand(access.receiver())?;
                let shown = receiver.syntax().text();
                let missing = || format!("`{shown}` has no field `{name}`");
                let (found, object) = match self.eval(cx, &receiver)? {
                    Val::Type { class, .. } => (find_field(&vm, class, &name)?, 0),
                    Val::Jdwp(Value::Object { id, .. }, declared) => {
                        let mut found = None;
                        if let Some(signature) = declared.filter(|s| s.starts_with('L')) {
                            if let Some(class) = self.declared_class(cx, id, &signature)? {
                                found = find_field(&vm, class, &name)?;
                            }
                        }
                        if found.is_none() && id != 0 {
                            found = find_field(&vm, vm.object_type(id)?, &name)?;
                        }
                        let is_static = found.as_ref().is_some_and(|(_, f)| f.is_static());
                        anyhow::ensure!(id != 0 || is_static, null_pointer(&shown));
                        if id != 0
                            && name == "length"
                            && vm.class_signature(vm.object_type(id)?)?.starts_with('[')
                        {
                            bail!("The length of an array can't be changed");
                        }
                        (found, id)
                    }
                    _ => bail!(missing()),
                };
                let (declaring, field) = found.with_context(missing)?;
                anyhow::ensure!(
                    object != 0 || field.is_static(),
                    tr!("`{name}` 不是静态字段", "`{name}` is not a static field")
                );
                if field.is_static() {
                    self.ensure_initialized(cx, declaring)?;
                }
                Ok(Place::Field {
                    declaring,
                    field,
                    object,
                })
            }
            ast::Expr::ArrayAccess(access) => {
                let array_expr = operand(access.array())?;
                let shown = array_expr.syntax().text();
                let array = self.eval(cx, &array_expr)?;
                let index = self.eval_value(cx, &operand(access.index())?)?;
                let index = match self.primitive(cx, &index)? {
                    Some(
                        v @ (Value::Byte(_) | Value::Short(_) | Value::Char(_) | Value::Int(_)),
                    ) => eval::convert_primitive(v, b'I').map_err(anyhow::Error::msg)?,
                    _ => bail!("The array index is not an int"),
                };
                let (Value::Int(index), Val::Jdwp(Value::Object { id: array, .. }, _)) =
                    (index, array)
                else {
                    bail!("`{shown}` is not an array");
                };
                anyhow::ensure!(array != 0, null_pointer(&shown));
                let runtime = vm.class_signature(vm.object_type(array)?)?;
                let element = runtime.strip_prefix('[');
                let element = element.with_context(|| format!("`{shown}` is not an array"))?;
                let length = vm.array_length(array)?;
                anyhow::ensure!(
                    (0..length).contains(&index),
                    "java.lang.ArrayIndexOutOfBoundsException: Index {index} out of bounds for length {length}"
                );
                Ok(Place::Element {
                    array,
                    index,
                    signature: element.to_owned(),
                })
            }
            other => bail!(
                "`{}` is nothing that a value can be assigned to",
                other.syntax().text()
            ),
        }
    }

    fn read_place(&mut self, cx: &Cx, place: &Place) -> anyhow::Result<Val> {
        let vm = &cx.vm;
        let values = match place {
            Place::Local { slot, signature } => {
                let slots = [(*slot, signature.as_bytes()[0])];
                vm.frame_values(cx.frame.thread, cx.frame.frame, &slots)?
            }
            Place::Field {
                declaring,
                field,
                object,
            } => return field_value(vm, *declaring, field.clone(), *object),
            Place::Element { array, index, .. } => vm.array_values(*array, *index, 1)?,
        };
        let value = *values.first().context("The JVM returned no value")?;
        Ok(Val::Jdwp(value, Some(place.signature().to_owned())))
    }

    /// Assigns, and gives the variable's value after that.
    fn put(
        &mut self,
        cx: &mut Cx,
        place: &Place,
        value: Val,
        is_literal: bool,
    ) -> anyhow::Result<Val> {
        let value = self.convert_for_assignment(cx, value, place.signature(), is_literal)?;
        let vm = cx.vm.clone();
        match place {
            Place::Local { slot, .. } => {
                vm.set_frame_value(cx.frame.thread, cx.frame.frame, *slot, &value)?;
            }
            Place::Field {
                declaring, field, ..
            } if field.is_static() => vm.set_static_value(*declaring, field.id, &value)?,
            Place::Field { field, object, .. } => vm.set_object_value(*object, field.id, &value)?,
            Place::Element { array, index, .. } => vm.set_array_value(*array, *index, &value)?,
        }
        self.read_place(cx, place)
    }

    /// The result of `+=` and `++` is made the type that the variable has.
    fn put_computed(
        &mut self,
        cx: &mut Cx,
        place: &Place,
        before: &Val,
        result: Val,
    ) -> anyhow::Result<Val> {
        let result = match (self.primitive(cx, before)?, result) {
            (Some(before), Val::Jdwp(value, _)) => Val::Jdwp(
                eval::convert_primitive(value, before.tag()).map_err(anyhow::Error::msg)?,
                None,
            ),
            (_, result) => result,
        };
        self.put(cx, place, result, false)
    }
}

/// `1`, `-1` or `'a'`.
fn is_number(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Literal(_) => true,
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|inner| is_number(&inner)),
        ast::Expr::UnaryExpr(unary) => unary.operand().is_some_and(|inner| is_number(&inner)),
        _ => false,
    }
}
