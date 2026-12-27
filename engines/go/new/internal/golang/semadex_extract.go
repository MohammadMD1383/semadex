// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"go/ast"
	"go/constant"
	"go/format"
	"go/parser"
	"go/token"
	"go/types"
	"slices"
	"strconv"
	"strings"
)

// semadexConst declares a constant again if it has no type of its own, else it returns "".
func semadexConst(o types.Object) string {
	c, ok := o.(*types.Const)
	if !ok {
		return ""
	}
	value := c.Val().ExactString()
	switch c.Type() {
	case types.Typ[types.UntypedBool], types.Typ[types.UntypedInt], types.Typ[types.UntypedString]:
	case types.Typ[types.UntypedRune]:
		n, _ := constant.Int64Val(c.Val())
		value = strconv.QuoteRune(rune(n))
	case types.Typ[types.UntypedFloat]:
		over, under, _ := strings.Cut(value, "/")
		if value = over + ".0"; under != "" {
			value += " / " + under + ".0"
		}
	default:
		return ""
	}
	return "const " + c.Name() + " = " + value
}

func typeAsCode(t types.Type, qual types.Qualifier) ast.Expr {
	text := types.TypeString(t, qual)
	if e, err := parser.ParseExpr(text); err == nil {
		return e
	}
	return ast.NewIdent(text)
}

// semadexTypeParams returns the type parameters that code taken out of a generic function needs, and
// the type arguments for the call if they don't follow from the others. A method has those of its
// receiver already.
func semadexTypeParams(info *types.Info, qual types.Qualifier, from *ast.FuncDecl, isMethod bool, params, results []*ast.Field, body *ast.BlockStmt) (*ast.FieldList, string) {
	var all []*ast.Field // one name each
	if fn, ok := info.Defs[from.Name].(*types.Func); ok && !isMethod {
		for tp := range fn.Signature().RecvTypeParams().TypeParams() {
			all = append(all, &ast.Field{Names: []*ast.Ident{ast.NewIdent(tp.Obj().Name())}, Type: typeAsCode(tp.Constraint(), qual)})
		}
	}
	if from.Type.TypeParams != nil {
		for _, f := range from.Type.TypeParams.List {
			for _, name := range f.Names {
				all = append(all, &ast.Field{Names: []*ast.Ident{ast.NewIdent(name.Name)}, Type: f.Type})
			}
		}
	}
	if len(all) == 0 {
		return nil, ""
	}
	mentions := func(name string, nodes ...ast.Node) bool {
		found := false
		for _, n := range nodes {
			ast.Inspect(n, func(n ast.Node) bool {
				id, ok := n.(*ast.Ident)
				found = found || ok && id.Name == name
				return !found
			})
		}
		return found
	}
	var given, code []ast.Node
	for _, f := range params {
		given = append(given, f.Type)
	}
	code = append(slices.Clone(given), body)
	for _, f := range results {
		code = append(code, f.Type)
	}
	used := make(map[*ast.Field]bool)
	for again := true; again; {
		again = false
		for _, f := range all {
			if !used[f] && mentions(f.Names[0].Name, code...) {
				used[f], again = true, true
				code = append(code, f.Type) // it can be about another one
			}
		}
	}
	list := new(ast.FieldList)
	var names []string
	follow := true
	for _, f := range all {
		if used[f] {
			names = append(names, f.Names[0].Name)
			follow = follow && mentions(f.Names[0].Name, given...)
			if last := len(list.List) - 1; last >= 0 && types.ExprString(list.List[last].Type) == types.ExprString(f.Type) {
				list.List[last].Names = append(list.List[last].Names, f.Names[0])
			} else {
				list.List = append(list.List, f)
			}
		}
	}
	if len(names) == 0 {
		return nil, ""
	}
	for _, f := range list.List {
		var text strings.Builder
		if err := format.Node(&text, token.NewFileSet(), f.Type); err == nil {
			f.Type = ast.NewIdent(text.String()) // without its place in the file
		}
	}
	if follow {
		return list, ""
	}
	return list, "[" + strings.Join(names, ", ") + "]"
}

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
