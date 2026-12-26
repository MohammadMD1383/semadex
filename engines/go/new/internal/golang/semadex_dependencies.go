// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"cmp"
	"context"
	"go/ast"
	"go/types"
	"slices"
	"strings"
	"sync"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A SemadexUse says that a file uses what another file, or a package outside of the project, declares.
type SemadexUse struct {
	From, To         string // import paths, that of a package's external tests without `_test`
	FromFile, ToFile string // ToFile is "" outside of the project, and where only the package is loaded
	Line             int    // of the first use
	Times            int
}

// SemadexDependencies returns who uses whom, for the files that only accepts.
func SemadexDependencies(ctx context.Context, snapshot *cache.Snapshot, only func(protocol.DocumentURI) bool) ([]SemadexUse, error) {
	all, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, err
	}
	// The variant for tests has all files of a package.
	slices.SortFunc(all, func(a, b *metadata.Package) int {
		return cmp.Or(cmp.Compare(len(b.CompiledGoFiles), len(a.CompiledGoFiles)), cmp.Compare(a.ID, b.ID))
	})
	inside := make(map[string]bool)
	in := make(map[protocol.DocumentURI]metadata.PackageID)
	var ids []metadata.PackageID
	for _, mp := range all {
		if mp.IsIntermediateTestVariant() || metadata.IsCommandLineArguments(mp.ID) {
			continue
		}
		inside[packagePath(string(mp.PkgPath), string(mp.Name))] = true
		need := false
		for _, uri := range mp.CompiledGoFiles {
			if _, ok := in[uri]; !ok && only(uri) {
				in[uri], need = mp.ID, true
			}
		}
		if need {
			ids = append(ids, mp.ID)
		}
	}
	var mu sync.Mutex
	var out []SemadexUse
	err = snapshot.SemadexEach(ctx, ids, func(pkg *cache.Package) {
		mp, info := pkg.Metadata(), pkg.TypesInfo()
		from := packagePath(string(mp.PkgPath), string(mp.Name))
		var found []SemadexUse
		for _, pgf := range pkg.CompiledGoFiles() {
			if in[pgf.URI] != mp.ID {
				continue
			}
			type target struct{ pkg, file string }
			uses := make(map[target]*SemadexUse)
			loaded := make(map[string]bool)
			note := func(to target, at ast.Node) {
				u := uses[to]
				if u == nil {
					u = &SemadexUse{From: from, To: to.pkg, FromFile: pgf.URI.Path(), ToFile: to.file, Line: pgf.Tok.Line(at.Pos())}
					uses[to] = u
				}
				u.Times++
				loaded[to.pkg] = true
			}
			for cur := range pgf.Cursor().Preorder((*ast.Ident)(nil)) {
				id := cur.Node().(*ast.Ident)
				obj := info.Uses[id]
				if obj == nil || obj.Pkg() == nil || obj.Pkg() == pkg.Types() {
					continue
				}
				if _, ok := obj.(*types.PkgName); ok {
					continue // what follows the dot counts
				}
				path := packagePath(obj.Pkg().Path(), obj.Pkg().Name())
				if path == from {
					continue
				}
				file := ""
				if inside[path] {
					if tok := pkg.FileSet().File(obj.Pos()); tok != nil {
						file = tok.Name()
					}
				}
				note(target{path, file}, id)
			}
			for _, spec := range pgf.File.Imports {
				dep := snapshot.Metadata(mp.DepsByImpPath[metadata.UnquoteImportPath(spec)])
				if dep == nil {
					continue
				}
				if path := packagePath(string(dep.PkgPath), string(dep.Name)); path != from && !loaded[path] {
					note(target{path, ""}, spec)
				}
			}
			for _, u := range uses {
				found = append(found, *u)
			}
		}
		mu.Lock()
		out = append(out, found...)
		mu.Unlock()
	})
	if err = cmp.Or(err, ctx.Err()); err != nil {
		return nil, err
	}
	return out, nil
}

func packagePath(path, name string) string {
	if strings.HasSuffix(name, "_test") {
		return strings.TrimSuffix(path, "_test")
	}
	return path
}
