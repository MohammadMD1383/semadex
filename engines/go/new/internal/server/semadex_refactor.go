// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/protocol/command"
	"golang.org/x/tools/gopls/internal/settings"
	"golang.org/x/tools/internal/jsonrpc2"
)

// Semadex shows what a code action does before it does it, so every action has to end in an edit
// that codeAction/resolve returns. Gopls has others: they open a browser, ask questions in a
// dialog, or have the client apply an edit while a command runs.

type collectKey struct{}

// collecting returns where the edits of a running command go instead of to the client, or nil.
func collecting(ctx context.Context) *[]protocol.DocumentChange {
	c, _ := ctx.Value(collectKey{}).(*[]protocol.DocumentChange)
	return c
}

// These commands only edit files.
var editing = []command.Command{
	command.AddDependency, command.EditGoDirective, command.GoGetPackage, command.RemoveDependency,
	command.Tidy, command.UpdateGoSum, command.UpgradeDependency,
}

// semadexData is the data of an action whose edit is computed later.
type semadexData struct {
	Op string `json:"semadex"`
	protocol.Command
	NewName string `json:"newName,omitempty"`
}

const opCommand = "command"

func (s *server) semadexActions(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range, actions []protocol.CodeAction, enabled func(protocol.CodeActionKind) bool) ([]protocol.CodeAction, error) {
	var out []protocol.CodeAction
	put := func(a protocol.CodeAction, data any) error {
		b, err := json.Marshal(data)
		if err != nil {
			return err
		}
		raw := json.RawMessage(b)
		a.Data, a.Command = &raw, nil
		out = append(out, a)
		return nil
	}
	for _, a := range actions {
		a.Title = strings.Replace(a.Title, "import:  ", "import: ", 1) // of one without a name of its own
		switch {
		case golang.SemadexPlaceholder(a.Kind) == "newVar" && golang.SemadexIsNil(ctx, snapshot, fh, rng): // it has no type
		case a.Kind == settings.GoToggleCompilerOptDetails || a.Kind == settings.GoplsDragonSlayer || a.Kind == settings.GoplsDocFeatures:
		case a.Edit != nil:
			a.Command = nil
			if ok, err := s.sound(ctx, snapshot, &a); err != nil {
				return nil, err
			} else if ok {
				out = append(out, a)
			}
		case a.Data != nil:
			var cmd protocol.Command
			if err := protocol.UnmarshalJSON(*a.Data, &cmd); err != nil {
				return nil, err
			}
			if err := put(a, semadexData{opCommand, cmd, golang.SemadexPlaceholder(a.Kind)}); err != nil {
				return nil, err
			}
		case a.Command != nil && slices.ContainsFunc(editing, func(c command.Command) bool { return c.String() == a.Command.Command }):
			if err := put(a, semadexData{opCommand, *a.Command, ""}); err != nil {
				return nil, err
			}
		}
	}
	if snapshot.FileKind(fh) != file.Go || golang.IsGenerated(ctx, snapshot, fh.URI()) {
		return out, nil
	}
	if !slices.ContainsFunc([]protocol.CodeActionKind{"refactor.rewrite", "refactor.extract", "refactor.inline", "refactor.move", "refactor.delete"}, enabled) {
		return out, nil
	}
	more, err := golang.SemadexRefactorings(ctx, snapshot, fh, rng)
	if err != nil {
		return nil, err
	}
	for _, r := range more {
		if kind := protocol.CodeActionKind(r.Op); enabled(kind) {
			if err := put(protocol.CodeAction{Title: r.Title(), Kind: kind}, r); err != nil {
				return nil, err
			}
		}
	}
	return out, nil
}

// sound reports whether the fix for a piece of advice leaves code that compiles, after it has corrected
// the imports if need be. An analyzer only looks at the place itself. A fix for an error may be one of
// several that are needed.
func (s *server) sound(ctx context.Context, snapshot *cache.Snapshot, a *protocol.CodeAction) (bool, error) {
	if a.Kind != protocol.QuickFix || a.Edit == nil || len(a.Diagnostics) == 0 ||
		slices.ContainsFunc(a.Diagnostics, func(d protocol.Diagnostic) bool { return d.Severity == protocol.SeverityError }) {
		return true, nil
	}
	changes := a.Edit.DocumentChanges
	if len(changes) == 0 || slices.ContainsFunc(changes, func(c protocol.DocumentChange) bool {
		return c.TextDocumentEdit == nil || !strings.HasSuffix(c.TextDocumentEdit.TextDocument.URI.Path(), ".go")
	}) || golang.SemadexVerify(ctx, snapshot, changes) == nil {
		return true, ctx.Err()
	}
	changes, err := golang.SemadexRepair(ctx, snapshot, slices.Clone(changes))
	if err != nil || golang.SemadexVerify(ctx, snapshot, changes) != nil {
		return false, ctx.Err()
	}
	a.Edit = protocol.NewWorkspaceEdit(changes...)
	return true, nil
}

// refusal shows a reason with the project's own paths.
func refusal(s *server, err error) error {
	msg := strings.ReplaceAll(err.Error(), "file://", "")
	if folders := s.session.Views(); len(folders) > 0 {
		msg = strings.ReplaceAll(msg, folders[0].Folder().Dir.Path()+"/", "")
	}
	msg, _, _ = strings.Cut(msg, " content:\n") // the inliner shows the whole file
	return jsonrpc2.NewError(int64(protocol.RequestFailed), msg)
}

// semadexResolve computes the edit of an action from semadexActions.
func (s *server) semadexResolve(ctx context.Context, ca *protocol.CodeAction) (bool, error) {
	if ca.Data == nil {
		return false, nil
	}
	var data semadexData
	if err := json.Unmarshal(*ca.Data, &data); err != nil || data.Op == "" {
		return false, nil
	}
	ctx, forget := cache.SemadexKeep(ctx)
	defer forget()
	refuse := func(err error) (bool, error) {
		if ctx.Err() != nil {
			return true, ctx.Err()
		}
		return true, refusal(s, err)
	}
	if data.Op != opCommand {
		var r golang.SemadexRefactoring
		if err := json.Unmarshal(*ca.Data, &r); err != nil {
			return true, err
		}
		fh, snapshot, release, err := s.session.FileOf(ctx, r.Loc.URI)
		if err != nil {
			return true, err
		}
		defer release()
		changes, err := golang.SemadexRefactor(ctx, snapshot, fh, r)
		if err != nil {
			return refuse(err)
		}
		if len(changes) == 0 {
			return refuse(fmt.Errorf("this changes nothing"))
		}
		var obstacles map[string]error
		if r.ChangesUses() {
			if changes, obstacles, err = s.refactorElsewhere(ctx, snapshot, r, changes); err != nil {
				return refuse(err)
			}
		}
		if err := s.verify(ctx, snapshot, changes); err != nil {
			if there, ok := errors.AsType[*buildError](err); ok && obstacles[there.build] != nil {
				err = fmt.Errorf("%w; there, %w", err, obstacles[there.build])
			}
			return refuse(err)
		}
		ca.Data, ca.Edit = nil, protocol.NewWorkspaceEdit(changes...)
		return true, nil
	}
	var changes []protocol.DocumentChange
	if slices.ContainsFunc(data.Arguments, func(a json.RawMessage) bool { return bytes.Contains(a, []byte(`"create_undeclared"`)) }) {
		ctx = golang.SemadexMayBeUnused(ctx)
	}
	ctx = context.WithValue(ctx, collectKey{}, &changes)
	params := &protocol.ExecuteCommandParams{Command: data.Command.Command, Arguments: data.Arguments}
	result, err := command.Dispatch(ctx, params, &commandHandler{s: s, params: params})
	if err != nil {
		return refuse(err)
	}
	edit, ok := result.(*protocol.WorkspaceEdit)
	if !ok || edit == nil {
		edit = protocol.NewWorkspaceEdit(changes...)
	}
	if len(edit.DocumentChanges) == 0 {
		return refuse(fmt.Errorf("this changes nothing"))
	}
	for _, ch := range edit.DocumentChanges {
		if ch.TextDocumentEdit == nil {
			continue
		}
		_, snapshot, release, err := s.session.FileOf(ctx, ch.TextDocumentEdit.TextDocument.URI)
		if err != nil {
			return true, err
		}
		defer release()
		if data.NewName != "" {
			if err := golang.SemadexNamed(ctx, snapshot, edit, data.NewName); err != nil {
				return refuse(err)
			}
		}
		if edit.DocumentChanges, err = golang.SemadexRepair(ctx, snapshot, edit.DocumentChanges); err != nil {
			return refuse(err)
		}
		if err := s.verify(ctx, snapshot, edit.DocumentChanges); err != nil {
			return refuse(err)
		}
		break
	}
	ca.Data, ca.Edit = nil, edit
	return true, nil
}
