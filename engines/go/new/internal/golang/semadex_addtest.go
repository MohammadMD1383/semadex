// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"fmt"
	"go/ast"
	"go/types"
	"path/filepath"
	"regexp"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/typeparams"
)

// testable reports whether a test could call the function.
func testable(f *changeFile, fn *types.Func) bool {
	sig, name := fn.Signature(), fn.Name()
	_, _, ok := semadexInstance(fn)
	return ok && !isTest(f.pgf.URI) && name != "_" && (name != "init" && name != "main" || sig.Recv() != nil)
}

// tableField matches what each row of the table has besides the arguments.
var tableField = regexp.MustCompile(`^(name|want(\d+|Err)?)$`)

// semadexField returns the name of the field of the table for a parameter.
func semadexField(param string) string {
	if tableField.MatchString(param) {
		return "arg" + strings.ToUpper(param[:1]) + param[1:]
	}
	return param
}

// semadexInstance returns the signature with types in place of its type parameters, if it has any.
func semadexInstance(fn *types.Func) (*types.Signature, []types.Type, bool) {
	sig := fn.Signature()
	n := sig.TypeParams().Len()
	if n == 0 && sig.RecvTypeParams().Len() == 0 {
		return sig, nil, true
	}
	if n == 0 || n > 4 || sig.Recv() != nil {
		return nil, nil, false
	}
	args := make([]types.Type, n)
	// put returns a type with the arguments chosen so far, or nil if it needs more than those.
	var put func(t types.Type) types.Type
	put = func(t types.Type) types.Type {
		switch t := types.Unalias(t).(type) {
		case *types.TypeParam:
			for i := range n {
				if sig.TypeParams().At(i) == t {
					return args[i]
				}
			}
		case *types.Basic:
			return t
		case *types.Named:
			if t.TypeArgs().Len() == 0 {
				return t
			}
		case *types.Slice:
			if e := put(t.Elem()); e != nil {
				return types.NewSlice(e)
			}
		case *types.Pointer:
			if e := put(t.Elem()); e != nil {
				return types.NewPointer(e)
			}
		case *types.Map:
			if k, e := put(t.Key()), put(t.Elem()); k != nil && e != nil {
				return types.NewMap(k, e)
			}
		case *types.Chan:
			if e := put(t.Elem()); e != nil {
				return types.NewChan(t.Dir(), e)
			}
		}
		return nil
	}
	var out *types.Signature
	var choose func() bool
	choose = func() bool {
		next, terms := -1, []types.Type(nil)
		for i := range n {
			if args[i] != nil {
				continue
			}
			var found []types.Type
			later := false // made of others, which come first
			for term := range typeparams.TypeSetOf(sig.TypeParams().At(i)).Terms() {
				if t := put(term.Type()); t != nil {
					found = append(found, t)
				} else {
					later = true
				}
			}
			if next < 0 || !later {
				next, terms = i, found
			}
			if !later {
				break
			}
		}
		if next < 0 {
			if t, err := types.Instantiate(nil, sig, args, true); err == nil {
				out, _ = t.(*types.Signature)
			}
			return out != nil
		}
		for _, t := range append([]types.Type{types.Typ[types.String], types.Typ[types.Int]}, terms...) {
			args[next] = t
			if choose() {
				return true
			}
		}
		args[next] = nil
		return false
	}
	if !choose() {
		return nil, nil, false
	}
	return out, args, true
}

// addTest adds a test for a function, unless its package has one of that name.
func (c *changeSet) addTest(fh file.Handle, loc protocol.Location) ([]protocol.DocumentChange, error) {
	f, err := c.file(fh.URI())
	if err != nil {
		return nil, err
	}
	d, ok := funcDeclAt(f, loc.Range)
	if !ok {
		return nil, fmt.Errorf("there is no function here")
	}
	name, err := testName(d.obj)
	if err != nil {
		return nil, err
	}
	// After a change of files, the graph has the tests again only once it was asked for.
	mps, err := c.snapshot.WorkspaceMetadata(c.ctx)
	if err != nil {
		return nil, err
	}
	for _, mp := range mps {
		if mp.ForTest != f.pkg.Metadata().PkgPath {
			continue
		}
		for _, uri := range mp.CompiledGoFiles {
			if !isTest(uri) {
				continue
			}
			tfh, err := c.snapshot.ReadFile(c.ctx, uri)
			if err != nil {
				return nil, err
			}
			pgf, err := c.snapshot.ParseGo(c.ctx, tfh, parsego.Full)
			if err != nil {
				continue
			}
			for _, decl := range pgf.File.Decls {
				if decl, ok := decl.(*ast.FuncDecl); ok && decl.Recv == nil && decl.Name.Name == name {
					return nil, fmt.Errorf("%s has %s already", filepath.Base(uri.Path()), name)
				}
			}
		}
	}
	changes, _, err := AddTestForFunc(c.ctx, c.snapshot, loc)
	return changes, err
}

// semadexTestFile returns the name of the file for a test of the function: x_test.go, but
// x_internal_test.go if x_test.go is of another package, which can't see all that the test needs.
func semadexTestFile(ctx context.Context, snapshot *cache.Snapshot, pkg *cache.Package, pgf *parsego.File, loc protocol.Location) string {
	base := strings.TrimSuffix(loc.URI.Base(), ".go")
	name := base + "_test.go"
	fh, err := snapshot.ReadFile(ctx, protocol.URIFromPath(filepath.Join(loc.URI.DirPath(), name)))
	if err != nil {
		return name
	}
	test, err := snapshot.ParseGo(ctx, fh, parsego.Header)
	if err != nil || test.File.Name.Name != pgf.File.Name.Name+"_test" {
		return name
	}
	start, _, err := pgf.RangePos(loc.Range)
	if err != nil {
		return name
	}
	for _, decl := range pgf.File.Decls {
		decl, ok := decl.(*ast.FuncDecl)
		if !ok || start < decl.Pos() || start > decl.End() {
			continue
		}
		hidden := !decl.Name.IsExported()
		see := func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok {
				if obj := pkg.TypesInfo().Uses[id]; obj != nil && obj.Pkg() == pkg.Types() && obj.Parent() == pkg.Types().Scope() && !obj.Exported() {
					hidden = true
				}
			}
			return true
		}
		ast.Inspect(decl.Type, see)
		if decl.Recv != nil {
			ast.Inspect(decl.Recv, see)
		}
		if hidden {
			return base + "_internal_test.go"
		}
	}
	return name
}
