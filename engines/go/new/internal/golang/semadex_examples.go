// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"iter"
	"os"
	"path/filepath"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
)

// SemadexRenameExamples returns the changes to the names of testable examples that go with a rename:
// ExampleBox_Open belongs to the method Open of Box, and go test fails if there is no such method.
func SemadexRenameExamples(ctx context.Context, snapshot *cache.Snapshot, newName string, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	names := make(map[string]map[string]string) // by folder: what follows Example, and its new name
	for _, ch := range changes {
		if ch.TextDocumentEdit == nil || strings.HasSuffix(ch.TextDocumentEdit.TextDocument.URI.Path(), "_test.go") {
			continue
		}
		fh, err := snapshot.ReadFile(ctx, ch.TextDocumentEdit.TextDocument.URI)
		if err != nil || !strings.HasSuffix(fh.URI().Path(), ".go") {
			continue
		}
		pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
		if err != nil {
			continue
		}
		edited := make(map[protocol.Position]bool)
		for _, e := range protocol.AsTextEdits(ch.TextDocumentEdit.Edits) {
			edited[e.Range.Start] = e.NewText == newName
		}
		add := func(prefix string, id *ast.Ident) {
			if rng, err := pgf.NodeRange(id); err == nil && edited[rng.Start] && id.IsExported() {
				dir := filepath.Dir(fh.URI().Path())
				if names[dir] == nil {
					names[dir] = make(map[string]string)
				}
				now := prefix + newName
				if prefix == "" && !ast.IsExported(newName) {
					now = "_" + newName // else it would be no example any more
				}
				names[dir][prefix+id.Name] = now
			}
		}
		for prefix, id := range exemplified(pgf.File) {
			add(prefix, id)
		}
	}
	var out []protocol.DocumentChange
	for dir, renamed := range names {
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		for _, entry := range entries {
			if !strings.HasSuffix(entry.Name(), "_test.go") {
				continue
			}
			fh, err := snapshot.ReadFile(ctx, protocol.URIFromPath(filepath.Join(dir, entry.Name())))
			if err != nil {
				continue
			}
			pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
			if err != nil {
				continue
			}
			var edits []protocol.TextEdit
			for _, decl := range pgf.File.Decls {
				d, ok := decl.(*ast.FuncDecl)
				if !ok || d.Recv != nil {
					continue
				}
				of, ok := strings.CutPrefix(d.Name.Name, "Example")
				if !ok {
					continue
				}
				for old, now := range renamed {
					if rest, ok := strings.CutPrefix(of, old); ok && (rest == "" || rest[0] == '_') {
						rng, err := pgf.NodeRange(d.Name)
						if err != nil {
							return nil, err
						}
						edits = append(edits, protocol.TextEdit{Range: rng, NewText: "Example" + now + rest})
						break
					}
				}
			}
			if len(edits) > 0 {
				out = append(out, protocol.DocumentChangeEdit(fh, edits))
			}
		}
	}
	return out, nil
}

// exemplified yields what an example can be named after, with the type in front for methods.
func exemplified(f *ast.File) iter.Seq2[string, *ast.Ident] {
	return func(yield func(string, *ast.Ident) bool) {
		for _, decl := range f.Decls {
			switch d := decl.(type) {
			case *ast.FuncDecl:
				prefix := ""
				if recv := receiverName(d); recv != "" {
					prefix = recv + "_"
				}
				if !yield(prefix, d.Name) {
					return
				}
			case *ast.GenDecl:
				for _, spec := range d.Specs {
					spec, ok := spec.(*ast.TypeSpec)
					if !ok {
						continue
					}
					if !yield("", spec.Name) {
						return
					}
					if t, ok := spec.Type.(*ast.InterfaceType); ok {
						for _, m := range t.Methods.List {
							for _, id := range m.Names {
								if !yield(spec.Name.Name+"_", id) {
									return
								}
							}
						}
					}
				}
			}
		}
	}
}

// SemadexKeepsExamples refuses changes that take away or move what an example is named after.
func SemadexKeepsExamples(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) error {
	contents, err := changedFiles(ctx, snapshot, changes)
	if err != nil || contents == nil {
		return err
	}
	gone := make(map[string]map[string]bool)
	note := func(uri protocol.DocumentURI, src []byte, is bool) {
		f, err := parser.ParseFile(token.NewFileSet(), uri.Path(), src, parser.SkipObjectResolution)
		if err != nil {
			return
		}
		dir := filepath.Dir(uri.Path())
		if gone[dir] == nil {
			gone[dir] = make(map[string]bool)
		}
		for prefix, id := range exemplified(f) {
			if is {
				gone[dir][prefix+id.Name] = true
			} else {
				delete(gone[dir], prefix+id.Name)
			}
		}
	}
	read := func(uri protocol.DocumentURI) []byte {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil
		}
		src, _ := fh.Content()
		return src
	}
	for _, is := range []bool{true, false} {
		for uri, after := range contents {
			if strings.HasSuffix(uri.Path(), ".go") && !isTest(uri) {
				if is {
					after = read(uri)
				}
				note(uri, after, is)
			}
		}
	}
	for dir, gone := range gone {
		if len(gone) == 0 {
			continue
		}
		entries, err := os.ReadDir(dir)
		if err != nil {
			continue
		}
		for _, entry := range entries {
			uri := protocol.URIFromPath(filepath.Join(dir, entry.Name()))
			if !isTest(uri) {
				continue
			}
			src, changed := contents[uri]
			if !changed {
				src = read(uri)
			}
			f, err := parser.ParseFile(token.NewFileSet(), uri.Path(), src, parser.SkipObjectResolution)
			if err != nil {
				continue
			}
			for _, decl := range f.Decls {
				d, ok := decl.(*ast.FuncDecl)
				if !ok || d.Recv != nil {
					continue
				}
				if of, ok := strings.CutPrefix(d.Name.Name, "Example"); ok {
					for name := range gone {
						if rest, ok := strings.CutPrefix(of, name); ok && (rest == "" || rest[0] == '_') {
							return fmt.Errorf("`%s` in %s is an example of it, and go test fails when that is gone", d.Name.Name, entry.Name())
						}
					}
				}
			}
		}
	}
	return nil
}
