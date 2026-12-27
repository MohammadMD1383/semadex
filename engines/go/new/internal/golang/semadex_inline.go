// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"go/types"
	"slices"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/go/types/typeutil"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/util/safetoken"
	"golang.org/x/tools/internal/refactor"
)

// semadexInlineOne completes the replacement of a local variable by its value: with its only use the
// variable goes, too, as Go allows none that is unused. It refuses where that changes what happens, or
// when.
func semadexInlineOne(pkg *cache.Package, pgf *parsego.File, curUse, curRHS inspector.Cursor, fix *analysis.SuggestedFix) error {
	info := pkg.TypesInfo()
	use, rhs := curUse.Node().(*ast.Ident), curRHS.Node().(ast.Expr)
	v, ok := info.Uses[use].(*types.Var)
	if !ok || v.Parent() == nil || v.Parent() == pkg.Types().Scope() {
		return nil
	}
	uses := 0
	for id, obj := range info.Uses {
		if obj == v && id != use {
			uses++
		}
	}
	line := func(p token.Pos) int { return safetoken.Position(pgf.Tok, p).Line }

	// What runs or is read, and what happens between there and the use.
	var call *ast.CallExpr
	reads := make(map[types.Object]bool)
	loads := false // from memory that others may change
	ast.Inspect(rhs, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.CallExpr:
			if !info.Types[n.Fun].IsType() && !info.Types[n.Fun].IsBuiltin() && call == nil {
				call = n
			}
		case *ast.UnaryExpr:
			loads = loads || n.Op == token.ARROW
		case *ast.StarExpr, *ast.IndexExpr:
			loads = loads || !info.Types[n.(ast.Expr)].IsType()
		case *ast.SelectorExpr:
			if s := info.Selections[n]; s != nil && s.Kind() == types.FieldVal {
				loads = true
			}
		case *ast.Ident:
			if v, ok := info.Uses[n].(*types.Var); ok && !v.IsField() {
				reads[v] = true
			}
		}
		return true
	})
	if call != nil && uses > 0 {
		return fmt.Errorf("`%s` would run once more, as `%s` has other uses", types.ExprString(call), use.Name)
	}
	var stmt ast.Node // that declares it
	var block *ast.BlockStmt
	for cur := range curRHS.Enclosing((*ast.AssignStmt)(nil), (*ast.DeclStmt)(nil)) {
		if cur.ParentEdgeKind() == edge.BlockStmt_List {
			stmt = cur.Node()
			block = cur.Parent().Node().(*ast.BlockStmt)
		}
		break
	}
	if call != nil || len(reads) > 0 || loads {
		// Code in a function or loop below the declaration may run later, or several times.
		if call != nil {
			for cur := range curUse.Enclosing((*ast.FuncLit)(nil), (*ast.ForStmt)(nil), (*ast.RangeStmt)(nil)) {
				if r, ok := cur.Node().(*ast.RangeStmt); ok && r.X.Pos() <= use.Pos() && use.End() <= r.X.End() {
					continue
				}
				if cur.Node().Pos() > rhs.End() {
					return fmt.Errorf("`%s` would run at another time, or several times, as the use on line %d is in a function or loop", types.ExprString(call), line(use.Pos()))
				}
				break
			}
		}
		var what error
		for n := range pgf.Cursor().Preorder((*ast.CallExpr)(nil), (*ast.AssignStmt)(nil), (*ast.IncDecStmt)(nil), (*ast.UnaryExpr)(nil), (*ast.SendStmt)(nil)) {
			node := n.Node()
			if node.Pos() < rhs.End() || node.Pos() >= use.Pos() || what != nil {
				continue
			}
			switch node := node.(type) {
			case *ast.CallExpr:
				if info.Types[node.Fun].IsType() || info.Types[node.Fun].IsBuiltin() || node.End() > use.Pos() {
					continue // the call that takes it, for example
				}
				if call != nil || loads {
					f, _ := typeutil.Callee(info, node).(*types.Func)
					if call == nil && f != nil && f.Pkg() != nil && (f.Pkg().Path() == "fmt" || f.Pkg().Path() == "strings" || f.Pkg().Path() == "log") {
						continue
					}
					what = fmt.Errorf("`%s` on line %d now runs after what `%s` is given, and would run before it", types.ExprString(node.Fun)+"()", line(node.Pos()), use.Name)
				}
			case *ast.AssignStmt:
				for _, l := range node.Lhs {
					if id, ok := ast.Unparen(l).(*ast.Ident); ok {
						if o := info.Uses[id]; o != nil && reads[o] {
							what = fmt.Errorf("`%s` gets another value on line %d, between the variable and its use", id.Name, line(id.Pos()))
						}
					} else if loads {
						what = fmt.Errorf("line %d changes a value between the variable and its use", line(l.Pos()))
					}
				}
			case *ast.IncDecStmt:
				if id, ok := ast.Unparen(node.X).(*ast.Ident); ok && reads[info.Uses[id]] || !ok && loads {
					what = fmt.Errorf("line %d changes a value between the variable and its use", line(node.Pos()))
				}
			case *ast.UnaryExpr:
				if node.Op == token.ARROW && (call != nil || loads) {
					what = fmt.Errorf("line %d waits for a channel between the variable and its use", line(node.Pos()))
				}
			}
		}
		if what != nil {
			return what
		}
	}
	if uses > 0 {
		return nil
	}
	if block == nil {
		return nil // `if x := f(); x > 0`; the result tells whether that works
	}
	switch s := stmt.(type) {
	case *ast.AssignStmt:
		if len(s.Lhs) != 1 {
			return nil
		}
	case *ast.DeclStmt:
		d := s.Decl.(*ast.GenDecl)
		if len(d.Specs) != 1 || len(d.Specs[0].(*ast.ValueSpec).Names) != 1 {
			return nil
		}
	}
	// Take the whole line, if nothing else is on it.
	start, end := stmt.Pos(), stmt.End()
	from, to, err := safetoken.Offsets(pgf.Tok, start, end)
	if err != nil {
		return err
	}
	left := bytes.LastIndexByte(pgf.Src[:from], '\n') + 1
	right := len(pgf.Src)
	if i := bytes.IndexByte(pgf.Src[to:], '\n'); i >= 0 {
		right = to + i + 1
	}
	if len(bytes.TrimSpace(pgf.Src[left:from])) == 0 && len(bytes.TrimSpace(pgf.Src[to:right])) == 0 {
		start, end = start-token.Pos(from-left), end+token.Pos(right-to)
	}
	if end > use.Pos() {
		return nil
	}
	fix.TextEdits = append([]analysis.TextEdit{{Pos: start, End: end}}, fix.TextEdits...)
	return nil
}

// regroups reports whether an expression in the place of another would change what belongs together:
// a - (b - c) is not a - b - c. gopls only thinks of operators that bind less than the one around.
func regroups(info *types.Info, at inspector.Cursor, e ast.Expr) bool {
	inner, ok := e.(*ast.BinaryExpr)
	outer, ok2 := at.Parent().Node().(*ast.BinaryExpr)
	if !ok || !ok2 || at.ParentEdgeKind() != edge.BinaryExpr_Y || inner.Op.Precedence() != outer.Op.Precedence() {
		return false
	}
	if inner.Op == outer.Op {
		switch inner.Op {
		case token.LAND, token.LOR, token.AND, token.OR, token.XOR:
			return false
		case token.ADD, token.MUL:
			t := info.TypeOf(outer)
			if t == nil {
				return true
			}
			b, ok := t.Underlying().(*types.Basic)
			return !ok || b.Info()&(types.IsInteger|types.IsString) == 0
		}
	}
	return true
}

// grouped puts what the inliner writes for a call into parentheses where the call was the right side of
// an operator that binds as much; see regroups.
func grouped(info *types.Info, call inspector.Cursor, edits []refactor.Edit) {
	for i, e := range edits {
		if e.Pos == call.Node().Pos() && e.End == call.Node().End() {
			if to, err := parser.ParseExpr(string(e.NewText)); err == nil && regroups(info, call, to) {
				edits[i].NewText = slices.Concat([]byte("("), e.NewText, []byte(")"))
			}
		}
	}
}
