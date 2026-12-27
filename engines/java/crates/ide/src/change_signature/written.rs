//! semadex: another signature for a method, written down as in Java instead of chosen in a dialog.

use base_db::Db;
use hir::{Definition, MethodId, Semantics};
use ide_db::search::find_references;
use syntax::ast;

use super::{
    change_signature_edit_with, change_signature_info, covering_decl, declaration_at, location,
    sig_of, ChangeSignatureInfo, ChangeSignatureParameterEdit, ChangeSignatureRequest, SigParam,
};
use crate::{rename::SourceChange, FilePosition};

/// The signature as declared, without annotations and the modifiers that stay.
pub(crate) fn signature(db: &dyn Db, position: FilePosition) -> Option<String> {
    change_signature_info(db, position).map(|info| shown(&info))
}

fn shown(info: &ChangeSignatureInfo) -> String {
    let parameters: Vec<String> = info
        .parameters
        .iter()
        .map(|p| format!("{} {}", p.ty, p.name))
        .collect();
    let mut text = String::new();
    for word in [&info.modifier, &info.return_type] {
        if !word.is_empty() {
            text.push_str(word);
            text.push(' ');
        }
    }
    text.push_str(&format!("{}({})", info.method_name, parameters.join(", ")));
    if !info.exceptions.is_empty() {
        text.push_str(&format!(" throws {}", info.exceptions.join(", ")));
    }
    text
}

/// Gives the method at `position` the signature `text`: all of it, or only the parameters. A new
/// parameter says what callers pass, as in `int count = 1`.
pub(crate) fn change_to(
    db: &dyn Db,
    position: FilePosition,
    text: &str,
) -> Result<SourceChange, String> {
    let info = change_signature_info(db, position)
        .ok_or("this declaration has no signature that could be changed")?;
    if text.trim() == shown(&info) {
        return Err(format!(
            "give the new signature as the name, such as `{}`",
            example(&info)
        ));
    }
    let request = requested(&info, text)?;
    refuse_used_parameters(db, position, &request)?;
    change_signature_edit_with(db, position, &request, None, true)
}

/// The parameters of a method, for code in another language that calls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureElsewhere {
    pub old: Vec<super::ChangeSignatureParameter>,
    pub new: Vec<ParameterElsewhere>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterElsewhere {
    pub name: String,
    /// Which of the old ones it is.
    pub old: Option<usize>,
    /// Of a new one, or where it's another than before.
    pub ty: Option<String>,
    /// What callers pass for a new one.
    pub value: Option<String>,
}

/// What code in another language has to know of the signature `text`. `None` if more than the
/// parameters is another one.
pub(crate) fn elsewhere(
    db: &dyn Db,
    position: FilePosition,
    text: &str,
) -> Option<SignatureElsewhere> {
    let info = change_signature_info(db, position)?;
    let request = requested(&info, text).ok()?;
    let is_same = request.method_name == info.method_name
        && request.modifier == info.modifier
        && request.return_type == info.return_type
        && request.exceptions == info.exceptions;
    if !is_same {
        return None;
    }
    let parameters = request.parameters.into_iter();
    let new = parameters.map(|p| {
        let old = info.parameters.iter().position(|o| o.name == p.name);
        ParameterElsewhere {
            ty: old
                .is_none_or(|i| info.parameters[i].ty != p.ty)
                .then_some(p.ty),
            name: p.name,
            old,
            value: p.default_value,
        }
    });
    Some(SignatureElsewhere {
        new: new.collect(),
        old: info.parameters,
    })
}

fn example(info: &ChangeSignatureInfo) -> String {
    let mut names: Vec<&str> = info.parameters.iter().map(|p| p.name.as_str()).collect();
    names.push("int count = 1");
    names.join(", ")
}

/// For each new parameter the old one of the same name.
pub(super) fn same_names(old: &[SigParam], new: &[SigParam]) -> Vec<Option<usize>> {
    let place = |p: &SigParam| old.iter().position(|o| o.name == p.name);
    new.iter().map(place).collect()
}

fn requested(info: &ChangeSignatureInfo, text: &str) -> Result<ChangeSignatureRequest, String> {
    let mut request = ChangeSignatureRequest {
        is_constructor: info.is_constructor,
        modifier: info.modifier.clone(),
        return_type: info.return_type.clone(),
        method_name: info.method_name.clone(),
        parameters: Vec::new(),
        exceptions: info.exceptions.clone(),
    };
    let text = text.trim();
    let parameters = match whole(text) {
        None => text,
        Some((head, parameters, rest)) => {
            read_head(info, head, &mut request)?;
            request.exceptions = match rest.strip_prefix("throws ") {
                Some(all) => split(all).into_iter().map(str::to_owned).collect(),
                None if rest.is_empty() => Vec::new(),
                None => return Err(format!("`{rest}` can't stand after the parameters")),
            };
            parameters
        }
    };
    for part in split(parameters) {
        request.parameters.push(read_parameter(info, part)?);
    }
    Ok(request)
}

/// What stands before, in and after the brackets of a whole signature.
fn whole(text: &str) -> Option<(&str, &str, &str)> {
    let open = text.find('(')?;
    let head = &text[..open];
    if head.trim().is_empty() || head.contains('=') || split(head).len() > 1 {
        return None;
    }
    let mut depth = 0;
    for (at, c) in text.char_indices().skip_while(|(at, _)| *at < open) {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some((head.trim(), &text[open + 1..at], text[at + 1..].trim()));
        }
    }
    None
}

/// Reads `private List<String> names`.
fn read_head(
    info: &ChangeSignatureInfo,
    head: &str,
    request: &mut ChangeSignatureRequest,
) -> Result<(), String> {
    let (before, name) = match head.rsplit_once(char::is_whitespace) {
        Some((before, name)) => (before.trim(), name),
        None => ("", head),
    };
    request.method_name = name.to_owned();
    let mut ty = before;
    let mut access = String::new();
    for word in ["public", "protected", "private"] {
        if let Some(rest) = ty.strip_prefix(word) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                access = word.to_owned();
                ty = rest.trim_start();
            }
        }
    }
    // A name alone, as in `total(b, a)`, says nothing of the rest.
    if !before.is_empty() {
        request.modifier = access;
    }
    for word in ["static", "final", "abstract", "synchronized", "default"] {
        if ty.split_whitespace().next() == Some(word) {
            return Err(format!("leave `{word}` out: it stays as it is"));
        }
    }
    match (info.is_constructor, ty.is_empty()) {
        (true, false) => return Err("a constructor has no result".to_owned()),
        (false, false) => request.return_type = ty.to_owned(),
        _ => {}
    }
    Ok(())
}

fn read_parameter(
    info: &ChangeSignatureInfo,
    part: &str,
) -> Result<ChangeSignatureParameterEdit, String> {
    let (declared, value) = match part.split_once('=') {
        Some((declared, value)) => (declared.trim(), Some(value.trim().to_owned())),
        None => (part, None),
    };
    let (ty, name) = match declared.rsplit_once(char::is_whitespace) {
        Some((ty, name)) => (Some(ty.trim()), name),
        None => (None, declared),
    };
    let ty = ty.map(|ty| ty.strip_prefix("final ").unwrap_or(ty));
    let old = info.parameters.iter().find(|p| p.name == name);
    let ty = match (old, ty, &value) {
        (Some(_), _, Some(_)) => {
            return Err(format!("`{name}` is there already, so callers pass it"));
        }
        (Some(_), Some(ty), None) => ty.to_owned(),
        (Some(old), None, None) => old.ty.clone(),
        (None, None, _) => {
            return Err(format!(
                "it has no parameter `{name}`; a new one needs a type and what callers pass, \
                 as in `int {name} = 1`"
            ));
        }
        (None, Some(ty), None) => {
            return Err(format!(
                "say what callers pass for the new parameter, as in `{ty} {name} = …`; \
                 `rename` gives an old one another name"
            ));
        }
        (None, Some(ty), Some(_)) => ty.to_owned(),
    };
    Ok(ChangeSignatureParameterEdit {
        name: name.to_owned(),
        ty,
        default_value: value,
    })
}

/// `text` at the commas that are in no brackets or strings. `<` is a bracket right after a name,
/// as in `Map<String, Integer>`.
fn split(text: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut angles, mut start) = (Vec::new(), 0, 0, 0);
    let mut quote = None;
    let mut before = ' ';
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if let Some(end) = quote {
            if !escaped && c == end {
                quote = None;
            }
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '<' if before.is_alphanumeric() || matches!(before, '_' | '$' | '.') => angles += 1,
            '>' if angles > 0 && before != '-' => angles -= 1,
            ',' if depth == 0 && angles == 0 => {
                parts.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
        before = c;
    }
    parts.push(text[start..].trim());
    parts.retain(|part| !part.is_empty());
    parts
}

/// A parameter that goes away must not be used any more, also where the method is overridden.
fn refuse_used_parameters(
    db: &dyn Db,
    position: FilePosition,
    request: &ChangeSignatureRequest,
) -> Result<(), String> {
    let Some(file) = base_db::source_file(db, position.file_id) else {
        return Ok(());
    };
    let root = base_db::parse(db, file).syntax_node();
    let Some(own) = declaration_at(&root, position.offset) else {
        return Ok(());
    };
    let Some(old) = sig_of(&own) else {
        return Ok(());
    };
    let gone: Vec<usize> = (0..old.params.len())
        .filter(|i| {
            !request
                .parameters
                .iter()
                .any(|p| p.name == old.params[*i].name)
        })
        .collect();
    if gone.is_empty() {
        return Ok(());
    }
    let sema = Semantics::new(db);
    let method = sema
        .method_of_decl(file, &own)
        .or_else(|| sema.local_class_method(file, &own));
    let family = match method {
        Some(method) if !request.is_constructor => crate::rename::method_family(db, method),
        _ => Vec::new(),
    };
    let others = family.into_iter().filter(|m| Some(*m) != method);
    let mut declarations = vec![(file, own)];
    declarations.extend(others.filter_map(|m| declaration_of(db, m)));
    for (file, declaration) in declarations {
        let Some(signature) = sig_of(&declaration) else {
            continue;
        };
        for param in gone.iter().filter_map(|i| signature.params.get(*i)) {
            let used = param
                .node
                .name()
                .and_then(|name: ast::Name| sema.classify_name(file, &name))
                .and_then(|def| find_references(db, &def).into_iter().next());
            if let Some(used) = used {
                let place = base_db::source_file(db, used.file_id)
                    .map(|file| location(db, file, used.range.start()));
                return Err(format!(
                    "`{}` is still used at {}",
                    param.name,
                    place.unwrap_or_default()
                ));
            }
        }
    }
    Ok(())
}

fn declaration_of(
    db: &dyn Db,
    method: MethodId,
) -> Option<(base_db::SourceFile, syntax::SyntaxNode)> {
    let source = Definition::Method(method).source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    Some((source.file, covering_decl(&root, source.full_range)?))
}
