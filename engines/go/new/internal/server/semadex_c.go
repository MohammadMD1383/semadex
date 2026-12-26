// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"context"
	"fmt"
	"slices"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

// C names in Go code lead to the C code, not to the Go file that cgo writes for them.

func cDefinition(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) ([]protocol.Location, bool, error) {
	c, err := golang.SemadexCAt(ctx, snapshot, fh, rng)
	if c == nil || err != nil {
		return nil, false, err
	}
	if len(c.Decls) == 0 {
		return nil, false, fmt.Errorf("%s comes from cgo or the C compiler itself", c.Name)
	}
	return c.Decls, true, nil
}

func cHover(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) (*protocol.Hover, bool, error) {
	c, err := golang.SemadexCAt(ctx, snapshot, fh, rng)
	if c == nil || err != nil || len(c.Decls) == 0 {
		return nil, false, err
	}
	text := "```c\n" + c.Text + "\n```"
	if c.Doc != "" {
		text += "\n\n" + c.Doc
	}
	if c.Go != "" {
		text += "\n\nIn Go: `" + c.Go + "`"
	}
	return &protocol.Hover{Range: rng, Contents: protocol.MarkupContent{Kind: protocol.Markdown, Value: text}}, true, nil
}

func cReferences(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, params *protocol.ReferenceParams) ([]protocol.Location, bool, error) {
	c, err := golang.SemadexCAt(ctx, snapshot, fh, params.Range)
	if c == nil || err != nil {
		return nil, false, err
	}
	refs, err := c.References(ctx)
	if !params.Context.IncludeDeclaration {
		refs = slices.DeleteFunc(refs, func(l protocol.Location) bool { return slices.Contains(c.Decls, l) })
	}
	return refs, err == nil, err
}

// cRename renames a C name in C and in Go. It returns false if there is none at the place.
func cRename(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range, to string) ([]protocol.DocumentChange, bool, error) {
	c, err := golang.SemadexCAt(ctx, snapshot, fh, rng)
	if c == nil || err != nil {
		return nil, false, err
	}
	changes, err := c.Rename(ctx, to)
	return changes, true, err
}

// cRenamable returns the C name at a place, if it can be renamed.
func cRenamable(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) (string, error) {
	c, err := golang.SemadexCAt(ctx, snapshot, fh, rng)
	if c == nil || err != nil {
		return "", err
	}
	return c.Name, c.Renamable(ctx)
}
