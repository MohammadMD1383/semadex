// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"cmp"
	"context"
	"go/ast"
	"go/types"
	"slices"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/util/safetoken"
	"golang.org/x/tools/internal/typesinternal"
)

// A SemadexPlace is a line of a file, 1-based.
type SemadexPlace struct {
	Path string
	Line int
}

// SemadexLibraryUses returns where the project uses what the packages declare, by package path and
// by name in it, such as `T`, `T.Method` or `T.Field`.
func SemadexLibraryUses(ctx context.Context, snapshot *cache.Snapshot, paths map[string]bool) (map[string]map[string][]SemadexPlace, error) {
	all, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, err
	}
	var ids []metadata.PackageID
	for _, mp := range all {
		if mp.IsIntermediateTestVariant() {
			continue
		}
		for path := range mp.DepsByPkgPath {
			if paths[string(path)] {
				ids = append(ids, mp.ID)
				break
			}
		}
	}
	slices.Sort(ids)
	out := make(map[string]map[string][]SemadexPlace)
	seen := make(map[protocol.DocumentURI]bool)
	for part := range slices.Chunk(ids, 50) {
		pkgs, err := snapshot.TypeCheck(ctx, part...)
		if err != nil {
			return nil, err
		}
		for _, pkg := range pkgs {
			owners := make(map[types.Object]string)
			known := make(map[*types.Package]bool)
			nameOf := func(obj types.Object) string {
				if p := obj.Pkg(); !known[p] {
					known[p] = true
					membersOf(p, owners)
				}
				if owner, ok := owners[obj]; ok {
					return owner + "." + obj.Name()
				}
				if typesinternal.IsPackageLevel(obj) {
					return obj.Name()
				}
				return ""
			}
			for _, pgf := range pkg.CompiledGoFiles() {
				if seen[pgf.URI] {
					continue
				}
				seen[pgf.URI] = true
				for n := range ast.Preorder(pgf.File) {
					id, ok := n.(*ast.Ident)
					if !ok {
						continue
					}
					obj := pkg.TypesInfo().Uses[id]
					if obj == nil || obj.Pkg() == nil || !paths[obj.Pkg().Path()] {
						continue
					}
					switch o := obj.(type) {
					case *types.Func:
						obj = o.Origin()
					case *types.Var:
						obj = o.Origin()
					}
					name := nameOf(obj)
					if name == "" {
						continue
					}
					path := obj.Pkg().Path()
					if out[path] == nil {
						out[path] = make(map[string][]SemadexPlace)
					}
					at := SemadexPlace{pgf.URI.Path(), safetoken.Line(pgf.Tok, id.Pos())}
					if list := out[path][name]; len(list) == 0 || list[len(list)-1] != at {
						out[path][name] = append(list, at)
					}
				}
			}
		}
	}
	for _, names := range out {
		for _, list := range names {
			slices.SortFunc(list, func(a, b SemadexPlace) int { return cmp.Or(cmp.Compare(a.Path, b.Path), cmp.Compare(a.Line, b.Line)) })
		}
	}
	return out, nil
}

// membersOf notes the type that each method and field of a package belongs to.
func membersOf(p *types.Package, owners map[types.Object]string) {
	for _, name := range p.Scope().Names() {
		t, ok := p.Scope().Lookup(name).(*types.TypeName)
		if !ok || t.IsAlias() {
			continue
		}
		named, ok := t.Type().(*types.Named)
		if !ok {
			continue
		}
		for m := range named.Methods() {
			owners[m] = name
		}
		switch u := named.Underlying().(type) {
		case *types.Struct:
			for f := range u.Fields() {
				if _, ok := owners[f]; !ok {
					owners[f] = name
				}
			}
		case *types.Interface:
			for m := range u.ExplicitMethods() {
				if _, ok := owners[m]; !ok {
					owners[m] = name
				}
			}
		}
	}
}
