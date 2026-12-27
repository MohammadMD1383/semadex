// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"go/ast"
	"go/token"
	"go/types"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/util/typesutil"
)

// typePlace reports whether an expression stands where only a type can, or, if maybe, also a type.
func typePlace(info *types.Info, cur inspector.Cursor) (only, maybe bool) {
	kind, i := cur.ParentEdge()
	parent := cur.Parent()
	switch kind {
	case edge.Field_Type, edge.ArrayType_Elt, edge.MapType_Key, edge.MapType_Value, edge.ChanType_Value, edge.CompositeLit_Type, edge.TypeAssertExpr_Type, edge.ValueSpec_Type, edge.TypeSpec_Type, edge.Ellipsis_Elt:
		return true, true
	case edge.StarExpr_X, edge.ParenExpr_X, edge.IndexExpr_X, edge.IndexListExpr_X:
		return typePlace(info, parent)
	case edge.IndexListExpr_Indices:
		return true, true
	case edge.IndexExpr_Index:
		t := info.TypeOf(parent.Node().(*ast.IndexExpr).X)
		_, function := t.(*types.Signature)
		v, ok := info.Types[parent.Node().(*ast.IndexExpr).X]
		only = function || ok && v.IsType()
		return only, only
	case edge.CallExpr_Fun:
		return false, true
	case edge.CallExpr_Args:
		id, ok := parent.Node().(*ast.CallExpr).Fun.(*ast.Ident)
		only = ok && i == 0 && (info.Uses[id] == types.Universe.Lookup("new") || info.Uses[id] == types.Universe.Lookup("make"))
		return only, only
	case edge.CaseClause_List:
		if body := parent.Parent(); body.ParentEdgeKind() == edge.TypeSwitchStmt_Body {
			return true, true
		}
	}
	return false, false
}

// indexed reports whether code takes elements or the length of an expression.
func indexed(info *types.Info, cur inspector.Cursor) bool {
	switch cur.ParentEdgeKind() {
	case edge.IndexExpr_X, edge.SliceExpr_X, edge.RangeStmt_X:
		return true
	case edge.CallExpr_Args:
		id, ok := cur.Parent().Node().(*ast.CallExpr).Fun.(*ast.Ident)
		return ok && (info.Uses[id] == types.Universe.Lookup("len") || info.Uses[id] == types.Universe.Lookup("cap"))
	}
	return false
}

func hasElements(t types.Type) bool {
	switch t := t.Underlying().(type) {
	case *types.Basic:
		return t.Info()&types.IsString != 0
	case *types.Pointer:
		return is[*types.Array](t.Elem().Underlying())
	case *types.Slice, *types.Array, *types.Map, *types.Chan:
		return true
	case *types.Interface: // of a type parameter
		return false
	}
	return false
}

// fits reports whether something could stand where the expression is, as far as that can be told
// without a compiler. It is for names that are nearly the unknown one, so that a typo in `true`
// doesn't lead to a constant called True.
func fits(info *types.Info, cur inspector.Cursor, o types.Object) bool {
	only, maybe := typePlace(info, cur)
	switch o := o.(type) {
	case *types.PkgName:
		if cur.ParentEdgeKind() != edge.SelectorExpr_X {
			return false
		}
		member := o.Imported().Scope().Lookup(cur.Parent().Node().(*ast.SelectorExpr).Sel.Name)
		return member != nil && member.Exported()
	case *types.TypeName:
		if !maybe {
			return false
		}
		if n, ok := cur.Node().(ast.Expr); ok && n != nil {
			count := 0
			switch p := cur.Parent().Node().(type) {
			case *ast.IndexExpr:
				if p.X == n {
					count = 1
				}
			case *ast.IndexListExpr:
				if p.X == n {
					count = len(p.Indices)
				}
			}
			if t, ok := o.Type().(interface{ TypeParams() *types.TypeParamList }); ok && t.TypeParams().Len() != count {
				return false
			}
		}
		return true
	case *types.Builtin:
		if cur.ParentEdgeKind() != edge.CallExpr_Fun {
			return false
		}
		k := cur.Parent().ParentEdgeKind()
		alone := k == edge.ExprStmt_X || k == edge.GoStmt_Call || k == edge.DeferStmt_Call
		switch o.Name() {
		case "print", "println", "panic", "clear", "close", "delete":
			return alone
		case "copy", "recover":
			return true
		}
		return !alone
	case *types.Label:
		return false
	}
	if only {
		return o == types.Universe.Lookup("nil") && cur.ParentEdgeKind() == edge.CaseClause_List
	}
	t := o.Type()
	if t == nil || t == types.Typ[types.Invalid] {
		return true // its own mistake
	}
	if cur.ParentEdgeKind() == edge.SelectorExpr_X {
		member, _, _ := types.LookupFieldOrMethod(t, true, o.Pkg(), cur.Parent().Node().(*ast.SelectorExpr).Sel.Name)
		return member != nil
	}
	if indexed(info, cur) {
		sig, function := t.Underlying().(*types.Signature)
		function = function && (sig.TypeParams() != nil || cur.ParentEdgeKind() == edge.RangeStmt_X)
		b, basic := t.Underlying().(*types.Basic)
		return hasElements(t) || function && cur.ParentEdgeKind() != edge.SliceExpr_X || is[*types.TypeParam](types.Unalias(t)) ||
			cur.ParentEdgeKind() == edge.RangeStmt_X && basic && b.Info()&types.IsInteger != 0
	}
	if cur.ParentEdgeKind() == edge.CallExpr_Fun {
		call := cur.Parent().Node().(*ast.CallExpr)
		sig, ok := t.Underlying().(*types.Signature)
		if !ok {
			return false
		}
		if n := len(call.Args); !(n == 1 && is[*types.Tuple](info.TypeOf(call.Args[0]))) && n != sig.Params().Len() && !(sig.Variadic() && n >= sig.Params().Len()-1) {
			return false
		}
		if sig.Results().Len() == 0 {
			k := cur.Parent().ParentEdgeKind()
			return k == edge.ExprStmt_X || k == edge.GoStmt_Call || k == edge.DeferStmt_Call
		}
		if sig.TypeParams() != nil || sig.Results().Len() != 1 {
			return true
		}
		t, cur = sig.Results().At(0).Type(), cur.Parent()
		if cur.ParentEdgeKind() == edge.ExprStmt_X {
			return true
		}
	}
	return holds(info, cur, t)
}

// holds reports whether the place takes a value of the type.
func holds(info *types.Info, cur inspector.Cursor, t types.Type) bool {
	switch cur.ParentEdgeKind() {
	case edge.AssignStmt_Lhs:
		return true // the values say little about what was declared
	case edge.AssignStmt_Rhs:
		if cur.Parent().Node().(*ast.AssignStmt).Tok == token.DEFINE {
			return true
		}
	}
	want := typesutil.FromContext(info, cur)
	if want == nil || is[*types.Tuple](want) || is[*types.TypeParam](types.Unalias(want)) || is[*types.TypeParam](types.Unalias(t)) {
		return true
	}
	return types.AssignableTo(t, want)
}

// keywordFor returns the statement of one word that is nearly the name, which is one by itself.
func keywordFor(cur inspector.Cursor, name string) string {
	if cur.ParentEdgeKind() != edge.ExprStmt_X {
		return ""
	}
	loop, function := false, false
	for c := range cur.Enclosing() {
		switch n := c.Node().(type) {
		case *ast.ForStmt, *ast.RangeStmt:
			loop = true
		case *ast.FuncDecl:
			function = n.Type.Results == nil
		case *ast.FuncLit:
			function = n.Type.Results == nil
		default:
			continue
		}
		if _, isLoop := c.Node().(*ast.FuncDecl); isLoop || is[*ast.FuncLit](c.Node()) {
			break
		}
	}
	for word, ok := range map[string]bool{"break": loop, "continue": loop, "return": function} {
		if ok && distance(word, name) <= len(word)/3 {
			return word
		}
	}
	return ""
}

// SemadexIsMember reports whether the name at a place is that of a method or a field.
func SemadexIsMember(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) bool {
	pkg, pgf, err := NarrowestPackageForFile(ctx, snapshot, fh.URI())
	if err != nil {
		return false
	}
	start, end, err := pgf.RangePos(rng)
	if err != nil {
		return false
	}
	cur, ok := pgf.Cursor().FindByPos(start, end)
	if !ok {
		return false
	}
	targets, err := objectsAt(pkg.TypesInfo(), cur)
	if err != nil || len(targets) == 0 {
		return false
	}
	switch obj := targets[0].obj.(type) {
	case *types.Var:
		return obj.IsField()
	case *types.Func:
		return obj.Signature().Recv() != nil
	}
	return false
}
