// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"fmt"
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"go/types"
	"slices"
	"strings"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/diff"
	"golang.org/x/tools/internal/refactor"
	"golang.org/x/tools/internal/typesinternal"
)

// spelled is a file whose calls name the type arguments that Go would infer. The inliner needs them.
type spelled struct {
	content []byte
	file    *ast.File
	tpkg    *types.Package
	info    *types.Info
	calls   []inspector.Cursor
	edits   []diff.Edit // that made content of what the file was
}

// spellTypeArguments returns the file with the type arguments of the calls written out, or nil if
// nothing is left out. All calls are of the same function.
func spellTypeArguments(logf func(string, ...any), pkg *cache.Package, uri protocol.DocumentURI, src []byte, file *ast.File, info *types.Info, calls []inspector.Cursor) (*spelled, error) {
	s := new(spelled)
	offset := func(pos token.Pos) int { return int(pos - file.FileStart) }
	whole := func(p *types.Package) string { return p.Path() }
	var want []string
	for _, cur := range calls {
		call := cur.Node().(*ast.CallExpr)
		fun, given := ast.Unparen(call.Fun), 0
		start, end := fun.End(), fun.End()
		switch f := fun.(type) {
		case *ast.IndexExpr:
			fun, given, start = f.X, 1, f.X.End()
		case *ast.IndexListExpr:
			fun, given, start = f.X, len(f.Indices), f.X.End()
		}
		id, _ := fun.(*ast.Ident)
		if sel, ok := fun.(*ast.SelectorExpr); ok {
			id = sel.Sel
		}
		inst, ok := info.Instances[id]
		if !ok {
			return nil, nil // not generic, or a method that the inliner refuses anyway
		}
		var args, full []string
		for t := range inst.TypeArgs.Types() {
			args = append(args, types.TypeString(t, typesinternal.FileQualifier(file, pkg.Types())))
			full = append(full, types.TypeString(t, whole))
		}
		want = append(want, strings.Join(full, ", "))
		if given < len(args) {
			s.edits = append(s.edits, diff.Edit{Start: offset(start), End: offset(end), New: "[" + strings.Join(args, ", ") + "]"})
		}
	}
	if len(s.edits) == 0 {
		return nil, nil
	}
	var err error
	if s.content, err = diff.ApplyBytes(src, s.edits); err != nil {
		return nil, err
	}
	fset := pkg.FileSet()
	if s.file, err = parser.ParseFile(fset, uri.Path(), s.content, parser.ParseComments|parser.SkipObjectResolution); err != nil {
		return nil, fmt.Errorf("the type arguments %s can't be written there", strings.Join(want, "; "))
	}
	if s.tpkg, s.info, err = reTypeCheck(logf, pkg, map[protocol.DocumentURI]*ast.File{uri: s.file}, true); err != nil {
		return nil, err
	}
	var starts []token.Pos
	for _, cur := range calls {
		starts = append(starts, s.file.FileStart+token.Pos(s.after(offset(cur.Node().(*ast.CallExpr).Lparen))))
	}
	for cur := range inspector.New([]*ast.File{s.file}).Root().Preorder((*ast.CallExpr)(nil)) {
		if slices.Contains(starts, cur.Node().(*ast.CallExpr).Lparen) {
			s.calls = append(s.calls, cur)
		}
	}
	if len(s.calls) != len(calls) {
		return nil, fmt.Errorf("the type arguments %s can't be written there", strings.Join(want, "; "))
	}
	// Preorder visits an outer call before the ones in it, as in f(f(1)). So look at them as a set.
	var got []string
	for _, cur := range s.calls {
		var full []string
		for c := range cur.ChildAt(edge.CallExpr_Fun, -1).Preorder((*ast.IndexExpr)(nil), (*ast.IndexListExpr)(nil)) {
			var indices []ast.Expr
			switch f := c.Node().(type) {
			case *ast.IndexExpr:
				indices = []ast.Expr{f.Index}
			case *ast.IndexListExpr:
				indices = f.Indices
			}
			for _, e := range indices {
				if t := s.info.TypeOf(e); t != nil {
					full = append(full, types.TypeString(t, whole))
				}
			}
			break
		}
		got = append(got, strings.Join(full, ", "))
	}
	slices.Sort(got)
	slices.Sort(want)
	if !slices.Equal(got, want) {
		return nil, fmt.Errorf("the type arguments %s can't be written there", strings.Join(want, "; "))
	}
	return s, nil
}

// after returns where an offset of the original file is in the content.
func (s *spelled) after(offset int) int {
	at := offset
	for _, e := range s.edits {
		if e.End <= offset {
			at += len(e.New) - (e.End - e.Start)
		}
	}
	return at
}

// before is the inverse of after, for places outside of what was written.
func (s *spelled) before(offset int) int {
	for _, e := range s.edits {
		if e.Start < offset {
			offset -= len(e.New) - (e.End - e.Start)
		}
	}
	return offset
}

// withoutTypeParameters takes the type parameters out of function literals, which can't have any. The
// inliner leaves them where it writes a generic function as a literal, with nothing that uses them.
func withoutTypeParameters(text []byte) []byte {
	file := token.NewFileSet().AddFile("", -1, len(text))
	var s scanner.Scanner
	s.Init(file, text, nil, 0)
	var out []byte
	last, depth, start := 0, 0, 0
	afterFunc := false
	for {
		pos, tok, _ := s.Scan()
		if tok == token.EOF {
			return append(out, text[last:]...)
		}
		switch {
		case depth == 0 && afterFunc && tok == token.LBRACK:
			depth, start = 1, file.Offset(pos)
		case depth > 0 && tok == token.LBRACK:
			depth++
		case depth > 0 && tok == token.RBRACK:
			if depth--; depth == 0 {
				out = append(out, text[last:start]...)
				last = file.Offset(pos) + 1
			}
		}
		afterFunc = tok == token.FUNC
	}
}

// withoutConversions takes away what the inliner of a generic function writes for each argument: a
// conversion to the type that it has already, as in `[]int(list)`. What src has too stays.
func withoutConversions(logf func(string, ...any), pkg *cache.Package, uri protocol.DocumentURI, src, content []byte) []byte {
	file, err := parser.ParseFile(pkg.FileSet(), uri.Path(), content, parser.ParseComments|parser.SkipObjectResolution)
	if err != nil {
		return content
	}
	_, info, err := reTypeCheck(logf, pkg, map[protocol.DocumentURI]*ast.File{uri: file}, true)
	if err != nil {
		return content
	}
	offset := func(pos token.Pos) int { return int(pos - file.FileStart) }
	var edits []diff.Edit
	for n := range ast.Preorder(file) {
		call, ok := n.(*ast.CallExpr)
		if !ok || len(call.Args) != 1 || !info.Types[call.Fun].IsType() || bytes.Contains(src, content[offset(call.Pos()):offset(call.End())]) {
			continue
		}
		arg := call.Args[0]
		switch a := arg.(type) {
		case *ast.CompositeLit:
			// `if x == T{} {` would not parse.
			if t := ast.Unparen(a.Type); is[*ast.Ident](t) || is[*ast.SelectorExpr](t) || is[*ast.IndexExpr](t) || is[*ast.IndexListExpr](t) {
				continue
			}
		case *ast.Ident, *ast.SelectorExpr, *ast.CallExpr, *ast.IndexExpr, *ast.FuncLit:
		default:
			continue
		}
		if tv := info.Types[arg]; tv.Value != nil || tv.IsNil() || tv.Type == nil || !types.Identical(tv.Type, info.TypeOf(call.Fun)) {
			continue
		}
		edits = append(edits,
			diff.Edit{Start: offset(call.Pos()), End: offset(arg.Pos())},
			diff.Edit{Start: offset(arg.End()), End: offset(call.End())})
	}
	after, err := diff.ApplyBytes(content, edits)
	if err != nil {
		return content
	}
	return after
}

// plainer returns the edits, less the conversions that they need not make.
func plainer(logf func(string, ...any), pkg *cache.Package, pgf *parsego.File, edits []refactor.Edit) ([]refactor.Edit, error) {
	start := pgf.File.FileStart
	var ds []diff.Edit
	for _, e := range edits {
		ds = append(ds, diff.Edit{Start: int(e.Pos - start), End: int(e.End - start), New: string(e.NewText)})
	}
	content, err := diff.ApplyBytes(pgf.Src, ds)
	if err != nil {
		return nil, err
	}
	var out []refactor.Edit
	for _, d := range diff.Bytes(pgf.Src, withoutConversions(logf, pkg, pgf.URI, pgf.Src, content)) {
		out = append(out, refactor.Edit{Pos: start + token.Pos(d.Start), End: start + token.Pos(d.End), NewText: []byte(d.New)})
	}
	return out, nil
}
