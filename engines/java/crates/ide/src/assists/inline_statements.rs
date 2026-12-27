//! semadex: the statements of a method in the place of its calls.

use hir::{class_data, Definition};
use ide_db::{
    search::{find_references, references_in_file},
    TextEdit,
};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize,
};

use super::refactor::{local_names_around, statement_removal_range};
use super::AssistCtx;
use crate::hierarchy_refactor::line_indent;

type Edits = Vec<(TextRange, String)>;

/// The method as its calls need it.
struct Inlined<'a> {
    decl: &'a ast::MethodDecl,
    /// All but a `return` at the end.
    statements: Vec<ast::Stmt>,
    result: Option<ast::Expr>,
    parameters: Vec<Parameter>,
    /// Each variable that the body declares: its name, and where it stands.
    locals: Vec<(String, Vec<TextRange>)>,
    /// Fields named without what they are of, and what can stand before them.
    fields: Vec<(TextRange, String, Option<String>)>,
    /// The declared result type, written in the caller's scope.
    returns: Option<String>,
}

struct Parameter {
    name: String,
    uses: Vec<TextRange>,
    /// `List<String>[]`; none where only the method knows the type.
    written: Option<String>,
}

/// The changes that put the statements of `method` where it is called and remove it, or why not.
pub(super) fn inline_statements(
    ctx: &AssistCtx<'_>,
    method: hir::MethodId,
    decl: &ast::MethodDecl,
) -> Result<Vec<TextEdit>, String> {
    let inlined = read(ctx, method, decl)?;
    let references = find_references(ctx.db, &Definition::Method(method));
    if references.is_empty() {
        return Err("nothing calls it here".to_owned());
    }
    let removed = statement_removal_range(ctx.text, decl.syntax().text_range());
    let mut edits = vec![TextEdit::replace(removed, "")];
    // What earlier calls brought into a method.
    let mut brought: Vec<(TextRange, FxHashSet<String>)> = Vec::new();
    let mut done: Vec<TextRange> = Vec::new();
    for reference in &references {
        if reference.file_id != ctx.file_id {
            return Err("it is used in another file".to_owned());
        }
        if decl.syntax().text_range().contains_range(reference.range) {
            return Err("it calls itself".to_owned());
        }
        let line = 1 + ctx.text[..usize::from(reference.range.start())]
            .matches('\n')
            .count();
        let at = |why: &str| format!("the use in line {line} {why}");
        let call = ctx
            .root
            .covering_element(reference.range)
            .ancestors()
            .take(3)
            .find_map(ast::MethodCall::cast)
            .ok_or_else(|| at("isn't a call"))?;
        if !matches!(call.receiver(), None | Some(ast::Expr::ThisExpr(_)))
            || ctx.sema.enclosing_class(ctx.file, call.syntax()) != Some(method.class)
        {
            return Err(at("is outside of its object or class"));
        }
        let place = Place::of(ctx, &call).map_err(|why| at(&why))?;
        let whole = place.statement.text_range();
        if done.iter().any(|other| other.intersect(whole).is_some()) {
            return Err(at("is in one statement with another one"));
        }
        done.push(whole);
        let member = member_around(call.syntax()).ok_or_else(|| at("isn't in a method"))?;
        // Method type parameters and local type declarations can change the
        // meaning of the types written in the callee when copied here.
        if member
            .children()
            .any(|n| ast::TypeParamList::can_cast(n.kind()))
            || member.descendants().any(|n| is_type_declaration(n.kind()))
        {
            return Err(at(
                "has local type names that may shadow the method's types",
            ));
        }
        let around = member.text_range();
        if !brought.iter().any(|(range, _)| *range == around) {
            brought.push((around, FxHashSet::default()));
        }
        let names = brought.iter_mut().find(|(range, _)| *range == around);
        let Some((_, names)) = names else { continue };
        let made = inlined
            .put(ctx, &call, &place, &member, names)
            .map_err(|why| at(&why))?;
        edits.extend(made);
    }
    edits.sort_by_key(|edit| edit.range.start());
    Ok(edits)
}

/// The method, constructor, initializer or field that `node` is in.
fn member_around(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().find(|n| {
        n.parent()
            .is_some_and(|p| p.kind() == SyntaxKind::CLASS_BODY)
    })
}

fn is_type_declaration(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
    )
}

fn is_in_nested_code(node: &SyntaxNode, outer: &SyntaxNode) -> bool {
    node.ancestors()
        .take_while(|n| n != outer)
        .any(|n| matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
}

fn read<'a>(
    ctx: &AssistCtx<'_>,
    method: hir::MethodId,
    decl: &'a ast::MethodDecl,
) -> Result<Inlined<'a>, String> {
    let body = decl.body().ok_or("it has no body")?;
    let data = class_data(ctx.db, method.class).ok_or("its class isn't readable")?;
    let flags = data.methods.get(method.idx as usize).map(|it| it.flags);
    if flags.is_some_and(|flags| flags.contains(hir::Modifiers::SYNCHRONIZED)) {
        return Err("it is `synchronized`".to_owned());
    }
    if body.syntax().text().to_string().contains("\"\"\"") {
        return Err("its text block may change when reindented".to_owned());
    }
    if decl.throws_clause().is_some() {
        return Err("it declares exceptions that a caller may catch".to_owned());
    }
    let mut statements: Vec<ast::Stmt> = body.statements().collect();
    let mut result = None;
    if let Some(ast::Stmt::ReturnStmt(last)) = statements.last() {
        result = last.expr();
        statements.pop();
    }
    let is_void = decl
        .return_type()
        .is_none_or(|ty| ty.syntax().text() == "void");
    if !is_void && result.is_none() {
        return Err("it doesn't end with a `return`".to_owned());
    }
    // A void invocation can syntactically complete normally even if its body
    // cannot. When removing it, avoid making the caller's following code
    // unreachable. An explicit trailing return establishes reachability.
    let has_trailing_return = body
        .statements()
        .last()
        .is_some_and(|stmt| matches!(stmt, ast::Stmt::ReturnStmt(_)));
    if is_void
        && !has_trailing_return
        && statements.last().is_some_and(|last| {
            !matches!(
                last,
                ast::Stmt::ExprStmt(_)
                    | ast::Stmt::LocalVarDecl(_)
                    | ast::Stmt::EmptyStmt(_)
                    | ast::Stmt::AssertStmt(_)
                    | ast::Stmt::ForeachStmt(_)
            )
        })
    {
        return Err("code after its end may never run".to_owned());
    }
    let type_parameters: Vec<String> = decl
        .type_param_list()
        .into_iter()
        .flat_map(|list| list.type_params())
        .filter_map(|it| it.name())
        .map(|name| name.text().to_string())
        .collect();
    let names_own_type = |node: &SyntaxNode| {
        node.descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token: SyntaxToken| type_parameters.iter().any(|own| own == token.text()))
    };
    for node in body.syntax().descendants() {
        let kind = node.kind();
        let nested = || is_in_nested_code(&node, body.syntax());
        if kind == SyntaxKind::RETURN_STMT && !nested() {
            let is_last = result.is_some()
                && body
                    .statements()
                    .last()
                    .is_some_and(|it| *it.syntax() == node);
            let is_empty_last = result.is_none()
                && body
                    .statements()
                    .last()
                    .is_some_and(|it| *it.syntax() == node);
            if !is_last && !is_empty_last {
                return Err("it has a `return` before its end".to_owned());
            }
        }
        if kind == SyntaxKind::LABELED_STMT {
            return Err("it has a label".to_owned());
        }
        if is_type_declaration(kind) && !nested() {
            return Err("it declares a class".to_owned());
        }
        if kind == SyntaxKind::CLASS_TYPE && names_own_type(&node) {
            return Err("its body names its own type parameter".to_owned());
        }
    }

    let written = |ty: &ast::Type, dims: usize| {
        (!names_own_type(ty.syntax()))
            .then(|| format!("{}{}", ty.syntax().text(), "[]".repeat(dims)))
    };
    let mut parameters = Vec::new();
    let listed = decl.param_list().into_iter().flat_map(|list| list.params());
    for parameter in listed {
        if parameter.is_varargs() {
            return Err("it takes any number of arguments".to_owned());
        }
        let name = parameter.name().ok_or("a parameter has no name")?;
        let Some(Definition::Local(local)) = ctx.sema.classify_name(ctx.file, &name) else {
            return Err("a parameter isn't readable".to_owned());
        };
        let ty = parameter.ty().ok_or("a parameter has no type")?;
        let references =
            references_in_file(ctx.db, ctx.file, &Definition::Local(local), &name.text());
        parameters.push(Parameter {
            name: name.text().to_string(),
            uses: references.iter().map(|it| it.range).collect(),
            written: written(&ty, parameter.extra_dims()),
        });
    }

    let mut locals = Vec::new();
    for name in body.syntax().descendants().filter_map(ast::Name::cast) {
        let Some(definition @ Definition::Local(_)) = ctx.sema.classify_name(ctx.file, &name)
        else {
            continue;
        };
        let mut places = vec![name.syntax().text_range()];
        let text = name.text();
        let uses = references_in_file(ctx.db, ctx.file, &definition, &text);
        places.extend(uses.iter().map(|it| it.range));
        places.sort_by_key(|it| it.start());
        places.dedup();
        locals.push((text.to_string(), places));
    }

    let mut fields = Vec::new();
    for name in body
        .syntax()
        .descendants()
        .filter_map(ast::NameExpr::cast)
        .filter_map(|it| it.name_ref())
    {
        let Some(Definition::Field(field)) = ctx.sema.classify_name_ref(ctx.file, &name) else {
            continue;
        };
        let is_nested = name
            .syntax()
            .ancestors()
            .take_while(|n| n != body.syntax())
            .any(|n| n.kind() == SyntaxKind::CLASS_BODY);
        let own = (field.class == method.class).then(|| data.fields.get(field.idx as usize));
        let qualifier = own.flatten().and_then(|it| {
            if it.flags.is_static() {
                (!data.name.is_empty() && !data.flags.contains(hir::Modifiers::ANONYMOUS))
                    .then(|| data.name.to_string())
            } else {
                (!is_nested).then(|| "this".to_owned())
            }
        });
        fields.push((
            name.syntax().text_range(),
            name.text().to_string(),
            qualifier,
        ));
    }

    let returns = decl
        .return_type()
        .and_then(|ty| written(&ty, decl.extra_dims()));
    Ok(Inlined {
        decl,
        statements,
        result,
        parameters,
        locals,
        fields,
        returns,
    })
}

/// The statement that a call is in.
struct Place {
    statement: SyntaxNode,
    /// The call is all of it: `call();`.
    is_statement: bool,
    /// It is all that an `if` or a loop runs, without `{}`.
    needs_block: bool,
}

impl Place {
    fn of(ctx: &AssistCtx<'_>, call: &ast::MethodCall) -> Result<Place, String> {
        let mut node = call.syntax().clone();
        let statement = loop {
            let parent = node.parent().ok_or("isn't in a statement")?;
            let kind = parent.kind();
            let comes_first = || parent.children().next().as_ref() == Some(&node);
            let is_later = match kind {
                SyntaxKind::LAMBDA_EXPR => return Err("is in a lambda without `{}`".to_owned()),
                SyntaxKind::NEW_EXPR => return Err("is in a constructor argument".to_owned()),
                SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_CASE | SyntaxKind::CLASS_BODY => {
                    return Err("isn't in a statement of its own".to_owned())
                }
                SyntaxKind::CONDITIONAL_EXPR => !comes_first(),
                SyntaxKind::BINARY_EXPR => {
                    let is_short = ast::BinaryExpr::cast(parent.clone())
                        .and_then(|it| it.op_token())
                        .is_some_and(|op| {
                            matches!(op.kind(), SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
                        });
                    is_short && !comes_first()
                }
                _ => false,
            };
            if is_later {
                return Err("only runs under a condition of its statement".to_owned());
            }
            let assigns = ast::AssignExpr::cast(parent.clone())
                .filter(|it| it.op_token().is_some_and(|op| op.kind() == SyntaxKind::EQ))
                .and_then(|it| it.lhs())
                .is_some_and(|target| match target {
                    ast::Expr::NameExpr(_) => true,
                    ast::Expr::FieldAccess(it) => {
                        matches!(it.receiver(), Some(ast::Expr::ThisExpr(_)))
                    }
                    _ => false,
                });
            for before in parent.children().take_while(|it| *it != node) {
                if assigns || !ast::Expr::can_cast(before.kind()) {
                    continue;
                }
                // Do not move the call ahead of a potentially throwing read,
                // unboxing conversion, class initialization, or other evaluation.
                let safe = match ast::Expr::cast(before.clone()) {
                    Some(ast::Expr::Literal(_) | ast::Expr::ThisExpr(_)) => true,
                    Some(ast::Expr::NameExpr(name)) => name
                        .name_ref()
                        .and_then(|r| ctx.sema.classify_name_ref(ctx.file, &r))
                        .is_some_and(|def| matches!(def, Definition::Class(_))),
                    _ => false,
                };
                if !safe {
                    return Err("comes after other code of its statement".to_owned());
                }
            }
            if ast::Stmt::can_cast(kind) || kind == SyntaxKind::LOCAL_VAR_DECL {
                break parent;
            }
            node = parent;
        };
        let is_known = matches!(
            statement.kind(),
            SyntaxKind::EXPR_STMT
                | SyntaxKind::LOCAL_VAR_DECL
                | SyntaxKind::RETURN_STMT
                | SyntaxKind::THROW_STMT
                | SyntaxKind::IF_STMT
                | SyntaxKind::SWITCH_STMT
                | SyntaxKind::FOREACH_STMT
        );
        let several = ast::LocalVarDecl::cast(statement.clone())
            .is_some_and(|it| it.declarators().count() > 1);
        if !is_known || several {
            return Err("isn't in a statement that others can come before".to_owned());
        }
        let around = statement.parent().ok_or("isn't in a block")?;
        let needs_block = match around.kind() {
            SyntaxKind::BLOCK => false,
            SyntaxKind::SWITCH_CASE | SyntaxKind::SWITCH_BLOCK => around
                .children_with_tokens()
                .any(|it| it.kind() == SyntaxKind::ARROW),
            SyntaxKind::IF_STMT => true,
            SyntaxKind::WHILE_STMT | SyntaxKind::FOR_STMT | SyntaxKind::FOREACH_STMT
                if around.children().last().as_ref() == Some(&statement) =>
            {
                true
            }
            _ => return Err("isn't in a block".to_owned()),
        };
        let is_statement = statement.kind() == SyntaxKind::EXPR_STMT
            && call.syntax().parent().as_ref() == Some(&statement);
        Ok(Place {
            statement,
            is_statement,
            needs_block,
        })
    }
}

impl Inlined<'_> {
    fn put(
        &self,
        ctx: &AssistCtx<'_>,
        call: &ast::MethodCall,
        place: &Place,
        member: &SyntaxNode,
        brought: &mut FxHashSet<String>,
    ) -> Result<Vec<TextEdit>, String> {
        if self.result.is_none() && !place.is_statement {
            return Err("needs a value".to_owned());
        }
        let arguments: Vec<ast::Expr> = call
            .arg_list()
            .map(|list| list.args().collect())
            .unwrap_or_default();
        if arguments.len() != self.parameters.len() {
            return Err("has other arguments".to_owned());
        }
        let is_name = |token: &SyntaxToken| token.kind() == SyntaxKind::IDENT;
        let mut taken: FxHashSet<String> = member
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .filter(is_name)
            .map(|token| token.text().to_owned())
            .chain(brought.iter().cloned())
            .collect();
        // Do not introduce or rename a local to the name of an unqualified field
        // (or its static class qualifier) referenced by the inlined body.
        for (_, name, qualifier) in &self.fields {
            taken.insert(name.clone());
            if let Some(q) = qualifier.as_deref().filter(|q| *q != "this") {
                taken.insert(q.to_owned());
            }
        }
        let mut hiding: FxHashSet<String> =
            local_names_around(ctx, call.syntax()).into_iter().collect();
        hiding.extend(brought.iter().cloned());

        let own: FxHashSet<&String> = self
            .locals
            .iter()
            .map(|(name, _)| name)
            .chain(self.parameters.iter().map(|it| &it.name))
            .collect();
        let mut free = |name: &str| -> String {
            let mut chosen = name.to_owned();
            let mut number = 1;
            while taken.contains(&chosen) || (chosen != name && own.contains(&chosen)) {
                chosen = format!("{name}{number}");
                number += 1;
            }
            taken.insert(chosen.clone());
            brought.insert(chosen.clone());
            chosen
        };

        let mut edits: Edits = Vec::new();
        let mut lines: Vec<String> = Vec::new();
        // A parameter is a snapshot of its argument, even when another
        // argument subsequently changes that local. The declared type preserves
        // conversions, overload selection and evaluation of unused arguments.
        for (parameter, argument) in self.parameters.iter().zip(&arguments) {
            let text = argument.syntax().text().to_string();
            let ty = parameter.written.as_ref().ok_or_else(|| {
                format!(
                    "needs a variable for `{}`, whose type is the method's own",
                    parameter.name
                )
            })?;
            let name = free(&parameter.name);
            if name != parameter.name {
                edits.extend(parameter.uses.iter().map(|it| (*it, name.clone())));
            }
            lines.push(format!("{ty} {name} = {text};"));
        }
        let mut renamed: Vec<(&String, String)> = Vec::new();
        for (name, places) in &self.locals {
            // Two variables of one name, one after the other, stay two of one name.
            let new = match renamed.iter().find(|(old, _)| *old == name) {
                Some((_, new)) => new.clone(),
                None => {
                    let new = free(name);
                    renamed.push((name, new.clone()));
                    new
                }
            };
            if new != *name {
                edits.extend(places.iter().map(|it| (*it, new.clone())));
            }
        }
        for (range, name, qualifier) in &self.fields {
            if !hiding.contains(name) {
                continue;
            }
            match qualifier {
                Some(it) if it == "this" || !hiding.contains(it) => {
                    edits.push((*range, format!("{it}.{name}")));
                }
                _ => return Err(format!("is where `{name}` has another meaning")),
            }
        }
        edits.sort_by_key(|(range, _)| range.start());

        let to = line_indent(ctx.text, place.statement.text_range().start());
        let body = self.decl.body().ok_or("it has no body")?;
        let mut end = body
            .syntax()
            .first_token()
            .map_or(body.syntax().text_range().start(), |it| {
                it.text_range().end()
            });
        let result_statement = body.statements().last().filter(|_| self.result.is_some());
        let body_start = end;
        let comment = |from: TextSize, until: TextSize, lines: &mut Vec<String>| {
            let text = &ctx.text[usize::from(from)..usize::from(until)];
            let found = text.trim();
            if found.is_empty() {
                return;
            }
            let is_beside = !text[..text.len() - text.trim_start().len()].contains('\n');
            match lines.last_mut().filter(|_| is_beside && from != body_start) {
                Some(last) => *last = format!("{last} {found}"),
                None => lines.push(self.moved(ctx, found, &to)),
            }
        };
        for statement in &self.statements {
            let range = statement.syntax().text_range();
            comment(end, range.start(), &mut lines);
            lines.push(self.moved(ctx, &rewritten(ctx.text, range, &edits), &to));
            end = range.end();
        }
        if let Some(last) = &result_statement {
            comment(end, last.syntax().text_range().start(), &mut lines);
        }

        let mut out = Vec::new();
        let mut value = None;
        if let Some(result) = &self.result {
            // Evaluate the result and its return conversion even if the caller
            // discards it. A typed temporary also preserves the call's static type.
            let text = rewritten(ctx.text, result.syntax().text_range(), &edits);
            let ty = self
                .returns
                .as_ref()
                .ok_or("needs a type that can't be written there")?;
            let name = free(if place.is_statement {
                "ignoredResult"
            } else {
                "result"
            });
            lines.push(format!("{ty} {name} = {text};"));
            if !place.is_statement {
                value = Some(name);
            }
        }
        let whole = place.statement.text_range();
        let inner = match place.needs_block {
            true => format!("{to}    "),
            false => to.clone(),
        };
        if place.needs_block {
            lines = lines
                .iter()
                .map(|it| it.replace(&format!("\n{to}"), &format!("\n{inner}")))
                .collect();
        }
        let (open, close) = match place.needs_block {
            true => (format!("{{\n{inner}"), format!("\n{to}}}")),
            false => (String::new(), String::new()),
        };
        match value {
            None if lines.is_empty() && !place.needs_block => {
                out.push(TextEdit::replace(
                    statement_removal_range(ctx.text, whole),
                    "",
                ));
            }
            None => {
                let text = lines.join(&format!("\n{inner}"));
                out.push(TextEdit::replace(whole, format!("{open}{text}{close}")));
            }
            Some(value) => {
                let mut text = open;
                for line in &lines {
                    text.push_str(line);
                    text.push_str(&format!("\n{inner}"));
                }
                if !text.is_empty() {
                    out.push(TextEdit::replace(TextRange::empty(whole.start()), text));
                }
                out.push(TextEdit::replace(call.syntax().text_range(), value));
                if !close.is_empty() {
                    out.push(TextEdit::replace(TextRange::empty(whole.end()), close));
                }
            }
        }
        Ok(out)
    }

    /// Lines of the body as far in as the place of the call is.
    fn moved(&self, ctx: &AssistCtx<'_>, text: &str, to: &str) -> String {
        let first = self.decl.body().and_then(|it| it.statements().next());
        let Some(first) = first.filter(|_| text.contains('\n') && !text.contains("\"\"\"")) else {
            return text.to_owned();
        };
        let from = line_indent(ctx.text, first.syntax().text_range().start());
        let mut lines = text.split('\n');
        let mut out = lines.next().unwrap_or_default().to_owned();
        for line in lines {
            out.push('\n');
            match line.strip_prefix(&from) {
                Some(rest) if !rest.is_empty() => out.push_str(&format!("{to}{rest}")),
                _ => out.push_str(line),
            }
        }
        out
    }
}

fn rewritten(text: &str, range: TextRange, edits: &Edits) -> String {
    let mut out = text[usize::from(range.start())..usize::from(range.end())].to_owned();
    for (at, new) in edits.iter().rev() {
        if range.contains_range(*at) {
            let at = *at - range.start();
            out.replace_range(usize::from(at.start())..usize::from(at.end()), new);
        }
    }
    out
}
