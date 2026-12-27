//! `textDocument/codeAction` and `codeAction/resolve`: the fixes of the
//! diagnostics in a range, and the source actions on the whole file —
//! organize the imports, fix all that is certain, invalidate the caches.

use ide::{Cancellable, TextEdit};
use lsp_types::{CodeAction, CodeActionKind, CodeActionOrCommand};
use serde_json::{Value, json};
use vfs::{FileId, LineIndex};

use super::convert;
use super::handlers::Snapshot;

/// What the client does with code actions beyond showing them.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) struct CodeActionSupport {
    /// It asks for an action's edit once it's chosen (`codeAction/resolve`
    /// resolving `edit`): the source actions are offered without
    /// computing them.
    pub(super) resolves_edits: bool,
    /// It shows an action that can't apply, with why (`disabled`).
    pub(super) shows_disabled: bool,
    /// semadex: it changes the Java code that an action says uses what is changed
    /// (`experimental.changesJava`).
    changes_java: bool,
}

impl CodeActionSupport {
    pub(super) fn of(capabilities: &lsp_types::ClientCapabilities) -> CodeActionSupport {
        let code_action = capabilities
            .text_document
            .as_ref()
            .and_then(|text_document| text_document.code_action.as_ref());
        let resolves_edits = code_action
            .and_then(|code_action| code_action.resolve_support.as_ref())
            .is_some_and(|support| support.properties.iter().any(|property| property == "edit"));
        let shows_disabled = code_action
            .and_then(|code_action| code_action.disabled_support)
            .unwrap_or(false);
        let experimental = capabilities.experimental.as_ref();
        let changes_java = experimental.is_some_and(|all| all["changesJava"] == json!(true));
        CodeActionSupport {
            resolves_edits,
            shows_disabled,
            changes_java,
        }
    }
}

/// The kinds of the actions offered, for the capabilities.
pub(super) fn kinds() -> Vec<CodeActionKind> {
    vec![
        CodeActionKind::QUICKFIX,
        CodeActionKind::REFACTOR,
        CodeActionKind::SOURCE,
        CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
        CodeActionKind::SOURCE_FIX_ALL,
    ]
}

/// An action on the whole file, computed on `codeAction/resolve` when the
/// client resolves edits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SourceAction {
    OrganizeImports,
    FixAll,
}

impl SourceAction {
    const ALL: [SourceAction; 2] = [SourceAction::OrganizeImports, SourceAction::FixAll];

    fn kind(self) -> CodeActionKind {
        match self {
            SourceAction::OrganizeImports => CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
            SourceAction::FixAll => CodeActionKind::SOURCE_FIX_ALL,
        }
    }

    fn title(self) -> &'static str {
        match self {
            SourceAction::OrganizeImports => "Organize imports",
            SourceAction::FixAll => "Fix the imports and the package line",
        }
    }

    /// Why it can't apply: there's nothing to do.
    fn nothing_to_do(self) -> &'static str {
        match self {
            SourceAction::OrganizeImports => "The imports are organized",
            SourceAction::FixAll => "Nothing certain to fix in the imports or the package line",
        }
    }

    /// Its name in an action's `data`.
    fn name(self) -> &'static str {
        match self {
            SourceAction::OrganizeImports => "organizeImports",
            SourceAction::FixAll => "fixAll",
        }
    }

    fn named(name: &str) -> Option<SourceAction> {
        SourceAction::ALL
            .into_iter()
            .find(|action| action.name() == name)
    }

    fn edits(self, snapshot: &Snapshot, file: FileId) -> Cancellable<Vec<TextEdit>> {
        match self {
            SourceAction::OrganizeImports => snapshot.analysis.organize_imports(file),
            SourceAction::FixAll => snapshot.analysis.fix_all(file),
        }
    }
}

/// The kinds a request asks for (`context.only`): all when it names none.
struct Wanted(Option<Vec<CodeActionKind>>);

impl Wanted {
    /// Whether an action of `kind` is asked for: one of the kinds named,
    /// or under one (`source.organizeImports` under `source`).
    fn includes(&self, kind: &CodeActionKind) -> bool {
        let Some(only) = &self.0 else {
            return true;
        };
        only.iter().any(|wanted| {
            let same = wanted.as_str() == kind.as_str();
            let under = kind
                .as_str()
                .strip_prefix(wanted.as_str())
                .is_some_and(|rest| rest.starts_with('.'));
            same || under
        })
    }

    /// Whether the request named `kind` itself: the user asked for that
    /// action, and is told why it can't apply.
    fn names(&self, kind: &CodeActionKind) -> bool {
        self.0
            .as_ref()
            .is_some_and(|only| only.iter().any(|wanted| wanted == kind))
    }

    /// Whether an action with no kind (downloading a JDK) is offered: only
    /// when no kinds were named.
    fn any(&self) -> bool {
        self.0.is_none()
    }
}

/// The fixes of the diagnostics overlapping the requested range; the
/// source actions; while there's no JDK, downloading one; invalidating
/// the caches.
pub(super) fn code_actions(
    snapshot: &Snapshot,
    params: lsp_types::CodeActionParams,
) -> Cancellable<Value> {
    let wanted = Wanted(params.context.only.clone());
    let mut actions = Vec::new();
    if wanted.includes(&CodeActionKind::QUICKFIX) {
        actions.extend(diagnostic_fixes(snapshot, &params)?);
    }
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    if let Some(file) = file.filter(|_| snapshot.code_actions.resolves_edits) {
        actions.extend(assists(snapshot, file, &params, &wanted)?);
    }
    if let Some(file) = file {
        for source in SourceAction::ALL {
            if wanted.includes(&source.kind()) {
                actions.extend(source_action(snapshot, file, &params, source, &wanted)?);
            }
        }
    }
    if snapshot.jdk_missing && wanted.any() {
        actions.push(command_action(
            "Download a JDK…",
            None,
            super::DOWNLOAD_JDK_COMMAND,
        ));
    }
    // A source action, offered anywhere: the way Zed runs a command.
    // semadex: not to an agent, for which semadex resolves edits.
    if wanted.includes(&CodeActionKind::SOURCE) && !snapshot.code_actions.resolves_edits {
        actions.push(command_action(
            "Invalidate caches and restart kotlin-analyzer",
            Some(CodeActionKind::SOURCE),
            super::INVALIDATE_COMMAND,
        ));
    }
    Ok(serde_json::to_value(actions).unwrap_or_default())
}

fn command_action(title: &str, kind: Option<CodeActionKind>, command: &str) -> CodeActionOrCommand {
    CodeActionOrCommand::CodeAction(CodeAction {
        title: title.to_owned(),
        kind,
        command: Some(lsp_types::Command {
            title: title.to_owned(),
            command: command.to_owned(),
            arguments: None,
        }),
        ..CodeAction::default()
    })
}

/// `source` on the file: with its edit, or to be resolved when the client
/// resolves edits; disabled with why it can't apply, or none, when it has
/// nothing to do.
fn source_action(
    snapshot: &Snapshot,
    file: FileId,
    params: &lsp_types::CodeActionParams,
    source: SourceAction,
    wanted: &Wanted,
) -> Cancellable<Option<CodeActionOrCommand>> {
    let mut action = CodeAction {
        title: source.title().to_owned(),
        kind: Some(source.kind()),
        ..CodeAction::default()
    };
    let edits = source.edits(snapshot, file)?;
    if edits.is_empty() {
        let tell_why = snapshot.code_actions.shows_disabled && wanted.names(&source.kind());
        if !tell_why {
            return Ok(None);
        }
        action.disabled = Some(lsp_types::CodeActionDisabled {
            reason: source.nothing_to_do().to_owned(),
        });
        return Ok(Some(CodeActionOrCommand::CodeAction(action)));
    }
    if snapshot.code_actions.resolves_edits {
        action.data = Some(json!({
            "textDocument": { "uri": params.text_document.uri },
            "source": source.name(),
        }));
    } else {
        action.edit = workspace_edit(snapshot, file, &params.text_document.uri, &edits)?;
    }
    Ok(Some(CodeActionOrCommand::CodeAction(action)))
}

/// semadex: the refactorings of the selected code. Those that can't be done say why.
fn assists(
    snapshot: &Snapshot,
    file: FileId,
    params: &lsp_types::CodeActionParams,
    wanted: &Wanted,
) -> Cancellable<Vec<CodeActionOrCommand>> {
    let Some(range) = selected(snapshot, file, params.range)? else {
        return Ok(Vec::new());
    };
    let mut actions = Vec::new();
    let java = snapshot.code_actions.changes_java;
    let mut offered = snapshot.analysis.assists(file, range, java)?;
    if let Some(name) = snapshot.analysis.movable(file, range)? {
        offered.push(ide::Assist {
            id: MOVE,
            title: "Move to another file".to_owned(),
            kind: "refactor.move",
            new_name: Some(name),
            disabled: None,
        });
    }
    for assist in offered {
        let kind = CodeActionKind::from(assist.kind);
        let hidden = assist.disabled.is_some() && !snapshot.code_actions.shows_disabled;
        if hidden || !wanted.includes(&kind) {
            continue;
        }
        let mut data = json!({
            "textDocument": { "uri": params.text_document.uri },
            "range": params.range,
            "assist": assist.id,
        });
        if let Some(name) = assist.new_name {
            data["newName"] = json!(name);
        }
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: assist.title,
            kind: Some(kind),
            data: Some(data),
            disabled: assist
                .disabled
                .map(|reason| lsp_types::CodeActionDisabled { reason }),
            ..CodeAction::default()
        }));
    }
    Ok(actions)
}

fn selected(
    snapshot: &Snapshot,
    file: FileId,
    range: lsp_types::Range,
) -> Cancellable<Option<syntax::TextRange>> {
    let text = snapshot.analysis.file_text(file)?;
    Ok(text.map(|text| {
        let offset = |position| convert::offset(&text, position, snapshot.encoding);
        syntax::TextRange::new(offset(range.start), offset(range.end))
    }))
}

const MOVE: &str = "move";

/// semadex: the refactorings that change what uses a declaration.
const CHANGES_USES: [&str; 4] = ["signature", "parameter.object", "invert", "inline"];

/// semadex: a path as someone writes it who works on `from`: a name is in the same folder,
/// and `src/main/kotlin/a/B.kt` is below the folder that has a `src`.
fn path_near(from: &std::path::Path, written: &str) -> std::path::PathBuf {
    let folder = from.parent().unwrap_or(from);
    let written = std::path::Path::new(written);
    let mut parts = written.components();
    let first = parts.next();
    let base = first.filter(|_| parts.next().is_some()).and_then(|first| {
        let mut above = folder.ancestors().skip(1);
        above.find(|above| above.join(first).is_dir())
    });
    base.unwrap_or(folder).join(written)
}

/// semadex: the change of a refactoring; `disabled` when the chosen name can't be used.
fn resolve_assist(snapshot: &Snapshot, action: &mut CodeAction, id: &str) -> Cancellable<()> {
    let data = action.data.clone().unwrap_or_default();
    let range = serde_json::from_value(data["range"].clone()).ok();
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    let (Some(range), Some(file)) = (range, file) else {
        return Ok(());
    };
    let Some(range) = selected(snapshot, file, range)? else {
        return Ok(());
    };
    let name = data["newName"].as_str();
    let java = snapshot.code_actions.changes_java;
    let change = match (id == MOVE, name) {
        (true, Some(name)) => {
            let Some(from) = snapshot.paths.get(file.index()) else {
                return Ok(());
            };
            let path = path_near(from, name);
            let to = snapshot.paths.iter().position(|known| *known == path);
            // Files that are gone keep their place among the paths.
            let to = to.map(FileId::from_index).filter(|_| path.is_file());
            if to.is_none() && path.exists() {
                Err(format!("`{}` is no file of the project", path.display()))
            } else {
                snapshot
                    .analysis
                    .relocated(file, range, from, &path, to, java)?
            }
        }
        _ => snapshot
            .analysis
            .resolve_assist(file, range, id, name, java)?,
    };
    match change {
        Ok((change, in_java)) => {
            if CHANGES_USES.contains(&id) {
                super::notes::unsure(snapshot, file, range.start as usize, "not changed")?;
            }
            action.edit = Some(super::editing::workspace_edit(snapshot, change)?);
            if !in_java.is_empty() {
                let mut data = data;
                let all = in_java.iter().map(|part| for_java(snapshot, part));
                data["java"] = json!(all.collect::<Cancellable<Vec<_>>>()?);
                action.data = Some(data);
            }
        }
        Err(reason) => action.disabled = Some(lsp_types::CodeActionDisabled { reason }),
    }
    Ok(())
}

/// semadex: what the client has to change in Java code.
fn for_java(snapshot: &Snapshot, part: &ide::InJava) -> Cancellable<Value> {
    use ide::JavaChange;
    let place = |file: FileId, name: syntax::TextRange| {
        let text = snapshot.analysis.file_text(file)?.unwrap_or_default();
        let index = LineIndex::with_unit(&text, snapshot.encoding);
        let position = convert::position(&index, &text, name.start as usize);
        let path = snapshot.paths.get(file.index());
        let uri = path.and_then(|path| convert::uri_of(path));
        Ok(json!({ "uri": uri, "position": position }))
    };
    let own = std::iter::once((part.file, part.name));
    let places = own.chain(part.family.iter().copied());
    let places: Vec<Value> = places
        .map(|(file, name)| place(file, name))
        .collect::<Cancellable<_>>()?;
    let change = match &part.change {
        JavaChange::Refused(why) => json!({ "refused": why }),
        JavaChange::Parameters {
            old,
            new,
            is_overridden,
            has_overloads,
        } => {
            let new: Vec<Value> = new
                .iter()
                .map(|p| json!({ "name": p.name, "declared": p.declared }))
                .collect();
            json!({ "parameters": { "old": old, "new": new, "overridden": is_overridden, "overloads": has_overloads } })
        }
        JavaChange::Invert { from, to } => json!({ "invert": { "from": from, "to": to } }),
        JavaChange::Facade(class) => json!({ "class": class }),
        JavaChange::Package(package) => json!({ "package": package }),
    };
    Ok(json!({ "places": places, "change": change }))
}

/// semadex: what Kotlin code needs when a method of Java gets other parameters.
fn follow_java(snapshot: &Snapshot, action: &mut CodeAction, data: &Value) -> Cancellable<()> {
    let position = serde_json::from_value(data["position"].clone()).ok();
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    let (Some(position), Some(file)) = (position, file) else {
        return Ok(());
    };
    let text = snapshot.analysis.file_text(file)?.unwrap_or_default();
    let offset = convert::offset(&text, position, snapshot.encoding);
    let list = |key: &str| {
        data["fromJava"][key]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let string = |value: &Value| value.as_str().map(str::to_owned);
    let old: Vec<(String, bool)> = list("old")
        .iter()
        .map(|p| {
            let name = string(&p["name"]).unwrap_or_default();
            (name, p["varargs"] == json!(true))
        })
        .collect();
    let new: Vec<ide::FromJava> = list("new")
        .iter()
        .map(|p| ide::FromJava {
            name: string(&p["name"]).unwrap_or_default(),
            old: p["old"].as_u64().map(|index| index as usize),
            ty: string(&p["type"]),
            value: string(&p["value"]),
        })
        .collect();
    let analysis = &snapshot.analysis;
    match analysis.follow_java_signature(file, offset, &old, &new)? {
        Ok(change) => {
            super::notes::unsure(snapshot, file, offset, "not changed")?;
            action.edit = Some(super::editing::workspace_edit(snapshot, change)?);
        }
        Err(reason) => action.disabled = Some(lsp_types::CodeActionDisabled { reason }),
    }
    Ok(())
}

/// `codeAction/resolve`: a source action with its edit.
pub(super) fn resolve(snapshot: &Snapshot, mut action: CodeAction) -> Cancellable<Value> {
    let data = action.data.clone().unwrap_or_default();
    if data.get("fromJava").is_some() {
        follow_java(snapshot, &mut action, &data)?;
        return Ok(serde_json::to_value(action).unwrap_or_default());
    }
    let assist = action
        .data
        .as_ref()
        .and_then(|data| data["assist"].as_str());
    if let Some(id) = assist.map(str::to_owned) {
        resolve_assist(snapshot, &mut action, &id)?;
        return Ok(serde_json::to_value(action).unwrap_or_default());
    }
    let source = action
        .data
        .as_ref()
        .and_then(|data| data.get("source"))
        .and_then(Value::as_str)
        .and_then(SourceAction::named);
    let uri: Option<lsp_types::Uri> = action
        .data
        .as_ref()
        .and_then(|data| data.pointer("/textDocument/uri"))
        .and_then(|uri| serde_json::from_value(uri.clone()).ok());
    let file = snapshot.request_file.filter(|_| snapshot.loaded);
    if let (Some(source), Some(uri), Some(file)) = (source, uri, file) {
        let edits = source.edits(snapshot, file)?;
        action.edit = workspace_edit(snapshot, file, &uri, &edits)?;
    }
    Ok(serde_json::to_value(action).unwrap_or_default())
}

/// `edits` to `file` as a workspace edit.
fn workspace_edit(
    snapshot: &Snapshot,
    file: FileId,
    uri: &lsp_types::Uri,
    edits: &[TextEdit],
) -> Cancellable<Option<lsp_types::WorkspaceEdit>> {
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(None);
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    Ok(Some(document_edit(uri, &index, &text, edits)))
}

fn document_edit(
    uri: &lsp_types::Uri,
    index: &LineIndex,
    text: &str,
    edits: &[TextEdit],
) -> lsp_types::WorkspaceEdit {
    let edits = edits
        .iter()
        .map(|edit| {
            lsp_types::OneOf::Left(lsp_types::TextEdit {
                range: convert::range(index, text, edit.range),
                new_text: edit.new_text.clone(),
            })
        })
        .collect();
    let document_edit = lsp_types::TextDocumentEdit {
        text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: None,
        },
        edits,
    };
    lsp_types::WorkspaceEdit {
        document_changes: Some(lsp_types::DocumentChanges::Edits(vec![document_edit])),
        ..lsp_types::WorkspaceEdit::default()
    }
}

/// The fixes of the diagnostics overlapping the requested range; a
/// diagnostic's only fix is the preferred one.
fn diagnostic_fixes(
    snapshot: &Snapshot,
    params: &lsp_types::CodeActionParams,
) -> Cancellable<Vec<CodeActionOrCommand>> {
    let Some(file) = snapshot.request_file.filter(|_| snapshot.loaded) else {
        return Ok(Vec::new());
    };
    let Some(text) = snapshot.analysis.file_text(file)? else {
        return Ok(Vec::new());
    };
    let index = LineIndex::with_unit(&text, snapshot.encoding);
    let start = convert::offset(&text, params.range.start, snapshot.encoding) as u32;
    let end = convert::offset(&text, params.range.end, snapshot.encoding) as u32;
    let mut actions = Vec::new();
    for diagnostic in snapshot
        .analysis
        .diagnostics(file, &snapshot.diagnostics_config)?
    {
        let overlaps = diagnostic.range.start <= end && start <= diagnostic.range.end;
        if !overlaps {
            continue;
        }
        let lsp_diagnostic = super::handlers::to_lsp(&index, &text, &diagnostic);
        let only_fix = diagnostic.fixes.len() == 1;
        for fix in diagnostic.fixes {
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: fix.label,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![lsp_diagnostic.clone()]),
                edit: Some(document_edit(
                    &params.text_document.uri,
                    &index,
                    &text,
                    &fix.edits,
                )),
                is_preferred: only_fix.then_some(true),
                ..CodeAction::default()
            }));
        }
    }
    Ok(actions)
}
