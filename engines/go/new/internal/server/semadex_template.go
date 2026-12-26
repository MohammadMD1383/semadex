// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"context"
	"fmt"
	"go/token"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

// Names in the templates of text/template and html/template, in files and in strings, lead to the
// Go code they stand for, and back.

func templateUses(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, rng protocol.Range) (*golang.SemadexTemplates, []golang.SemadexTemplateUse, error) {
	t, err := golang.SemadexTemplatesOf(ctx, snapshot)
	if err != nil {
		return nil, nil, err
	}
	return t, t.At(uri, rng), nil
}

func templateUse(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, rng protocol.Range) (u golang.SemadexTemplateUse, ok bool, err error) {
	_, us, err := templateUses(ctx, snapshot, uri, rng)
	if len(us) == 0 || err != nil {
		return u, false, err
	}
	return us[0], true, nil
}

func templateDefinition(ctx context.Context, snapshot *cache.Snapshot, params *protocol.DefinitionParams) (out []protocol.Location, ok bool, err error) {
	_, us, err := templateUses(ctx, snapshot, params.TextDocument.URI, params.Range)
	for _, u := range us {
		if !slices.Contains(out, u.Decl) {
			out = append(out, u.Decl)
		}
	}
	return out, len(us) > 0, err
}

func (s *server) templateHover(ctx context.Context, snapshot *cache.Snapshot, params *protocol.HoverParams) (*protocol.Hover, bool, error) {
	u, ok, err := templateUse(ctx, snapshot, params.TextDocument.URI, params.Range)
	if !ok || err != nil {
		return nil, false, err
	}
	if u.Template {
		text := fmt.Sprintf("template %q", u.Name)
		return &protocol.Hover{Range: u.Loc.Range, Contents: protocol.MarkupContent{Kind: protocol.Markdown, Value: text}}, true, nil
	}
	fh, err := snapshot.ReadFile(ctx, u.Decl.URI)
	if err != nil {
		return nil, false, err
	}
	h, err := golang.Hover(ctx, snapshot, fh, u.Decl.Range, nil)
	if h == nil || err != nil {
		h, err = &protocol.Hover{Contents: protocol.MarkupContent{Kind: protocol.Markdown, Value: "```go\n" + u.Type + "\n```"}}, nil
	}
	h.Range = u.Loc.Range
	return h, true, err
}

// templateReferences answers for a place in a template, or for the name of one in Go code.
func (s *server) templateReferences(ctx context.Context, snapshot *cache.Snapshot, params *protocol.ReferenceParams) (out []protocol.Location, ok bool, err error) {
	t, us, err := templateUses(ctx, snapshot, params.TextDocument.URI, params.Range)
	if err != nil || len(us) == 0 {
		return nil, false, err
	}
	if us[0].Template {
		for _, loc := range t.Family(us) {
			if params.Context.IncludeDeclaration || !slices.ContainsFunc(t.Uses, func(u golang.SemadexTemplateUse) bool { return u.Template && u.Decl == loc }) {
				out = append(out, loc)
			}
		}
		return out, true, nil
	}
	for _, u := range us {
		p := *params
		p.TextDocument.URI, p.Range, p.Position = u.Decl.URI, u.Decl.Range, u.Decl.Range.Start
		more, err := s.References(ctx, &p)
		if err != nil {
			return nil, false, err
		}
		for _, loc := range more {
			if !slices.Contains(out, loc) {
				out = append(out, loc)
			}
		}
	}
	return out, true, nil
}

func referencesInTemplates(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range, refs []protocol.Location) ([]protocol.Location, error) {
	t, err := golang.SemadexTemplatesOf(ctx, snapshot)
	if err != nil || !slices.ContainsFunc(t.Uses, func(u golang.SemadexTemplateUse) bool { return !u.Template }) {
		return refs, err
	}
	decls, err := golang.SemadexDeclarations(ctx, snapshot, fh, rng)
	if err != nil {
		return refs, nil // a package, for example
	}
	for _, loc := range t.Of(decls) {
		if !slices.Contains(refs, loc) {
			refs = append(refs, loc)
		}
	}
	return refs, nil
}

// renameTemplate renames from a place in a template, or the name of a template in Go code.
func (s *server) renameTemplate(ctx context.Context, snapshot *cache.Snapshot, params *protocol.RenameParams) (*protocol.WorkspaceEdit, bool, error) {
	t, us, err := templateUses(ctx, snapshot, params.TextDocument.URI, params.Range)
	if err != nil || len(us) == 0 {
		return nil, false, err
	}
	u := us[0]
	if !u.Template {
		if u.Key {
			return nil, false, fmt.Errorf("%s is a key of a FuncMap; change it there and in the templates that use it", u.Name)
		}
		p := *params
		p.TextDocument.URI, p.Range, p.Position = u.Decl.URI, u.Decl.Range, u.Decl.Range.Start
		edit, err := s.Rename(ctx, &p)
		return edit, true, err
	}
	if params.NewName == "" || strings.ContainsAny(params.NewName, "\"`\\\n") {
		return nil, false, fmt.Errorf("%q can't be the name of a template", params.NewName)
	}
	if slices.ContainsFunc(t.Uses, func(o golang.SemadexTemplateUse) bool { return o.Template && o.Name == params.NewName }) {
		return nil, false, fmt.Errorf("there is a template %q already", params.NewName)
	}
	family := t.Family(us)
	for _, loc := range family {
		if loc.Range.Start == loc.Range.End {
			return nil, false, fmt.Errorf("the template %q is named by its file, or in Go by New", u.Name)
		}
	}
	changes, err := templateEdits(ctx, snapshot, family, params.NewName)
	if err != nil {
		return nil, false, err
	}
	return protocol.NewWorkspaceEdit(changes...), true, nil
}

func templateEdits(ctx context.Context, snapshot *cache.Snapshot, at []protocol.Location, text string) (changes []protocol.DocumentChange, err error) {
	byFile := make(map[protocol.DocumentURI][]protocol.TextEdit)
	var files []protocol.DocumentURI
	for _, loc := range at {
		if byFile[loc.URI] == nil {
			files = append(files, loc.URI)
		}
		byFile[loc.URI] = append(byFile[loc.URI], protocol.TextEdit{Range: loc.Range, NewText: text})
	}
	for _, uri := range files {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil, err
		}
		changes = append(changes, protocol.DocumentChangeEdit(fh, byFile[uri]))
	}
	return changes, nil
}

// renameInTemplates renames in templates what a change renames in Go code. A template may be executed
// with data of several types. What it uses then has the same name in all of them, and keeps it.
func (s *server) renameInTemplates(ctx context.Context, snapshot *cache.Snapshot, params *protocol.RenameParams, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	t, err := golang.SemadexTemplatesOf(ctx, snapshot)
	if err != nil {
		return nil, err
	}
	name := params.NewName
	var at []protocol.Location
	for again := true; again; {
		again = false
		edited := make(map[protocol.Location]bool)
		for _, ch := range changes {
			if ch.TextDocumentEdit != nil {
				for _, e := range protocol.AsTextEdits(ch.TextDocumentEdit.Edits) {
					edited[protocol.Location{URI: ch.TextDocumentEdit.TextDocument.URI, Range: e.Range}] = e.NewText == name
				}
			}
		}
		at = nil
	uses:
		for _, u := range t.Uses {
			if !edited[u.Decl] || u.Template || u.Key || slices.Contains(at, u.Loc) {
				continue
			}
			place := fmt.Sprintf("%s:%d", u.Loc.URI.Path(), u.Loc.Range.Start.Line+1)
			if !token.IsExported(name) {
				return nil, fmt.Errorf("%s is used in a template, at %s, and templates only see exported names", u.Name, place)
			}
			for _, o := range t.At(u.Loc.URI, u.Loc.Range) {
				if o.Loc != u.Loc || edited[o.Decl] {
					continue
				}
				fh, err := snapshot.ReadFile(ctx, o.Decl.URI)
				if err != nil {
					return nil, err
				}
				p := *params
				p.TextDocument.URI, p.Range, p.Position = o.Decl.URI, o.Decl.Range, o.Decl.Range.Start
				more, err := golang.Rename(ctx, snapshot, fh, p.Range, name)
				if err == nil {
					more, err = s.renameInOtherBuilds(ctx, snapshot, fh, &p, more)
				}
				if err != nil {
					return nil, fmt.Errorf("at %s a template also uses %s, which has to have the same name: %w", place, o.Type, err)
				}
				changes, again = mergeChanges(changes, more), true
				break uses
			}
			at = append(at, u.Loc)
		}
	}
	more, err := templateEdits(ctx, snapshot, at, name)
	return mergeChanges(changes, more), err
}
