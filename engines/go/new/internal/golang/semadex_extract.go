// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"go/ast"
	"go/types"
	"slices"
)

// semadexKeepErrorOnly takes results out of an extracted function that are the same constant wherever it
// returns an error, such as the 0 of `return 0, err`: the caller can write them itself. The first n
// results of each return statement are not from the original function.
func semadexKeepErrorOnly(block *ast.BlockStmt, n int, vars []*returnVariable, check *ast.IfStmt) []*returnVariable {
	var returns []*ast.ReturnStmt
	ast.Inspect(block, func(node ast.Node) bool {
		switch node := node.(type) {
		case *ast.FuncLit:
			return false
		case *ast.ReturnStmt:
			returns = append(returns, node)
		}
		return true
	})
	back, ok := check.Body.List[0].(*ast.ReturnStmt)
	if !ok || len(returns) == 0 || len(back.Results) != len(vars) || slices.ContainsFunc(returns, func(r *ast.ReturnStmt) bool { return len(r.Results) != n+len(vars) }) {
		return vars
	}
	for i := len(vars) - 2; i >= 0; i-- {
		first := returns[0].Results[n+i]
		if !fixedValue(first) || slices.ContainsFunc(returns, func(r *ast.ReturnStmt) bool {
			return !fixedValue(r.Results[n+i]) || types.ExprString(r.Results[n+i]) != types.ExprString(first)
		}) {
			continue
		}
		back.Results = slices.Clone(back.Results)
		back.Results[i] = vars[i].zeroVal
		if types.ExprString(first) != types.ExprString(vars[i].zeroVal) {
			switch e := first.(type) {
			case *ast.BasicLit:
				back.Results[i] = &ast.BasicLit{Kind: e.Kind, Value: e.Value}
			case *ast.Ident:
				back.Results[i] = ast.NewIdent(e.Name)
			default:
				continue
			}
		}
		for _, r := range returns {
			r.Results = slices.Delete(slices.Clone(r.Results), n+i, n+i+1)
		}
		vars = slices.Delete(slices.Clone(vars), i, i+1)
	}
	return vars
}

func fixedValue(e ast.Expr) bool {
	switch e := e.(type) {
	case *ast.BasicLit:
		return true
	case *ast.Ident:
		return e.Name == "nil" || e.Name == "true" || e.Name == "false"
	case *ast.CompositeLit:
		return len(e.Elts) == 0 && e.Type != nil
	}
	return false
}
