// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"regexp"
	"strings"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/typesinternal"
)

const (
	opHandle   = "refactor.rewrite.handleError"
	opSurround = "refactor.rewrite.surround"
	opUnwrap   = "refactor.rewrite.unwrap"
)

// inList reports whether a statement is one of a list, so that others can stand beside it.
func inList(cur inspector.Cursor) bool {
	switch cur.ParentEdgeKind() {
	case edge.BlockStmt_List, edge.CaseClause_Body, edge.CommClause_Body:
		return true
	}
	return false
}

// statementAt returns the innermost statement of a list around a position.
func (f *changeFile) statementAt(pos token.Pos) (inspector.Cursor, bool) {
	for pos < f.pgf.File.FileEnd && strings.ContainsAny(f.source(pos, pos+1), " \t") {
		pos++
	}
	cur, ok := f.pgf.Cursor().FindByPos(pos, pos)
	if !ok {
		return cur, false
	}
	for c := range cur.Enclosing() {
		if _, ok := c.Node().(ast.Stmt); ok && inList(c) {
			return c, f.line(c.Node().Pos()) == f.line(pos)
		}
	}
	return cur, false
}

// unhandled returns the call in a statement that ignores the error the call returns last, and
// how many results the call has.
func unhandled(info *types.Info, s ast.Node) (*ast.CallExpr, int) {
	var e ast.Expr
	left := 0
	switch s := s.(type) {
	case *ast.ExprStmt:
		e = s.X
	case *ast.AssignStmt:
		if len(s.Rhs) != 1 || s.Tok != token.ASSIGN && s.Tok != token.DEFINE {
			return nil, 0
		}
		e, left = s.Rhs[0], len(s.Lhs)
		if id, ok := s.Lhs[left-1].(*ast.Ident); ok && id.Name == "_" {
			left = -left
		}
	}
	call, ok := ast.Unparen(e).(*ast.CallExpr)
	if e == nil || !ok || info.TypeOf(call) == nil {
		return nil, 0
	}
	last, n := info.TypeOf(call), 1
	if t, ok := last.(*types.Tuple); ok {
		if n = t.Len(); n == 0 {
			return nil, 0
		}
		last = t.At(n - 1).Type()
	}
	if !types.Identical(last, types.Universe.Lookup("error").Type()) {
		return nil, 0
	}
	// `x := f()`, where f returns an error too, doesn't compile.
	if left != 0 && left != -n && left != n-1 {
		return nil, 0
	}
	if fn, ok := typeutilCallee(info, call).(*types.Func); ok && fn.Pkg() != nil && fn.Pkg().Path() == "fmt" && strings.HasPrefix(fn.Name(), "Print") {
		return nil, 0
	}
	return call, n
}

func typeutilCallee(info *types.Info, call *ast.CallExpr) types.Object {
	switch fun := ast.Unparen(call.Fun).(type) {
	case *ast.Ident:
		return info.Uses[fun]
	case *ast.SelectorExpr:
		return info.Uses[fun.Sel]
	}
	return nil
}

// onError is what a function usually does with an error it can't deal with.
func (f *changeFile) onError(cur inspector.Cursor, qual types.Qualifier) string {
	info := f.pkg.TypesInfo()
	first := true
	for fn := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		var sig *types.Signature
		main := false
		switch n := fn.Node().(type) {
		case *ast.FuncDecl:
			obj, ok := info.Defs[n.Name].(*types.Func)
			if !ok {
				return "panic(err)"
			}
			sig = obj.Signature()
			main = n.Recv == nil && n.Name.Name == "main" && f.pkg.Types().Name() == "main"
		case *ast.FuncLit:
			sig, _ = info.TypeOf(n).(*types.Signature)
		}
		if sig == nil {
			break
		}
		if n := sig.Results().Len(); first && n > 0 && types.Identical(sig.Results().At(n-1).Type(), types.Universe.Lookup("error").Type()) {
			var values []string
			for v := range sig.Results().Variables() {
				zero, _ := typesinternal.ZeroString(v.Type(), qual)
				values = append(values, zero)
			}
			values[n-1] = "err"
			return "return " + strings.Join(values, ", ")
		}
		for v := range sig.Params().Variables() {
			if v.Name() == "" || v.Name() == "_" {
				continue
			}
			switch strings.TrimPrefix(types.TypeString(v.Type(), nil), "*") {
			case "testing.T", "testing.B", "testing.F", "testing.TB":
				return v.Name() + ".Fatal(err)"
			case "net/http.ResponseWriter":
				if first && sig.Results().Len() == 0 {
					return "http.Error(" + v.Name() + ", err.Error(), http.StatusInternalServerError); return"
				}
			}
		}
		if main && first {
			return "log.Fatal(err)"
		}
		first = false
	}
	return "panic(err)"
}

var member = regexp.MustCompile(`(^|[^\w.)\]])([a-z]\w*)\.([A-Z]\w*)`)

// importsFor imports what code that the user wrote for a position names without an import.
func (c *changeSet) importsFor(f *changeFile, src string, pos token.Pos) error {
	scope := f.pkg.Types().Scope().Innermost(pos)
	for _, m := range member.FindAllStringSubmatch(regexp.MustCompile("\"(?:[^\"\\\\]|\\\\.)*\"|`[^`]*`").ReplaceAllString(src, `""`), -1) {
		if scope != nil && scopeHas(scope, m[2], pos) {
			continue
		}
		path, err := c.findPackage(f, m[2], m[3])
		if err != nil {
			return err
		}
		f.qualify(path, m[2], m[3], pos)
	}
	return nil
}

func (c *changeSet) handleError(f *changeFile, cur inspector.Cursor, then string) ([]protocol.DocumentChange, error) {
	info := f.pkg.TypesInfo()
	call, n := unhandled(info, cur.Node())
	if call == nil {
		return nil, fmt.Errorf("no error is ignored here")
	}
	if then == "" {
		return nil, fmt.Errorf("give the statement to run when there is an error")
	}
	s := cur.Node().(ast.Stmt)
	if err := c.importsFor(f, then, s.Pos()); err != nil {
		return nil, err
	}
	handler := "err != nil {\n" + strings.ReplaceAll(then, "; ", "\n") + "\n}"
	a, ok := s.(*ast.AssignStmt)
	if !ok || n == 1 {
		f.replace(s.Pos(), call.Pos(), "if "+strings.Repeat("_, ", n-1)+"err := ")
		f.replace(call.End(), s.End(), "; "+handler)
		return c.changes()
	}
	names := f.source(a.Lhs[0].Pos(), a.Lhs[n-2].End()) + ", err"
	if a.Tok == token.ASSIGN {
		scope := f.pkg.Types().Scope().Innermost(s.Pos())
		if owner, obj := scope.LookupParent("err", s.Pos()); obj == nil || owner == f.pkg.Types().Scope() || !is[*types.Var](obj) {
			names = "var err error\n" + names
		}
	}
	f.replace(a.Lhs[0].Pos(), a.Lhs[len(a.Lhs)-1].End(), names)
	f.replace(s.End(), s.End(), "\nif "+handler)
	return c.changes()
}

// statements returns the neighbours in one list that a range covers, if it covers them whole.
func (f *changeFile) statements(start, end token.Pos) []ast.Stmt {
	for start < end && strings.ContainsAny(f.source(start, start+1), " \t\r\n") {
		start++
	}
	for start < end && strings.ContainsAny(f.source(end-1, end), " \t\r\n") {
		end--
	}
	if start == end {
		return nil
	}
	first, ok := f.statementAt(start)
	if !ok || first.Node().Pos() != start {
		return nil
	}
	var out []ast.Stmt
	for cur, ok := first, true; ok && cur.Node().Pos() < end; cur, ok = cur.NextSibling() {
		s, isStmt := cur.Node().(ast.Stmt)
		if !isStmt || s.End() > end {
			return nil
		}
		out = append(out, s)
	}
	return out
}

// jumps finds a statement that leaves code by its surroundings: a return, or a break or continue
// for a loop outside.
func jumps(nodes []ast.Stmt, returns, loops bool) (found ast.Stmt) {
	var visit func(n ast.Node, inLoop, inSwitch bool)
	visit = func(root ast.Node, inLoop, inSwitch bool) {
		ast.Inspect(root, func(n ast.Node) bool {
			if n == nil || n == root {
				return true
			}
			switch n := n.(type) {
			case *ast.FuncLit:
				return false
			case *ast.ForStmt, *ast.RangeStmt:
				visit(n, true, true)
				return false
			case *ast.SwitchStmt, *ast.TypeSwitchStmt, *ast.SelectStmt:
				visit(n, inLoop, true)
				return false
			case *ast.ReturnStmt:
				if returns {
					found = n
				}
			case *ast.BranchStmt:
				if loops && n.Label == nil && (n.Tok == token.CONTINUE && !inLoop || n.Tok == token.BREAK && !inSwitch) {
					found = n
				}
			}
			return true
		})
	}
	visit(&ast.BlockStmt{List: nodes}, false, false)
	return found
}

var aroundCode = regexp.MustCompile(`^(if|for|func|go func|defer func)\b`)

func (c *changeSet) surround(f *changeFile, start, end token.Pos, with string) ([]protocol.DocumentChange, error) {
	list := f.statements(start, end)
	if len(list) == 0 {
		return nil, fmt.Errorf("select whole statements")
	}
	with = strings.TrimSpace(strings.TrimSuffix(strings.TrimSpace(strings.TrimSuffix(strings.TrimSpace(with), "}")), "{"))
	with = strings.TrimSuffix(with, "()")
	m := aroundCode.FindStringSubmatch(with)
	if m == nil {
		return nil, fmt.Errorf("give `if condition`, `for ...`, `func`, `go func` or `defer func`, not `%s`", with)
	}
	pos := list[0].Pos()
	if err := c.importsFor(f, with, pos); err != nil {
		return nil, err
	}
	head, foot := with+" {\n", "\n}"
	switch m[1] {
	case "for":
		if s := jumps(list, false, true); s != nil {
			return nil, fmt.Errorf("`%s` at %s would then belong to the new loop", f.source(s.Pos(), s.End()), c.at(f, s.Pos()))
		}
	case "if":
	default:
		if with != m[1] {
			return nil, fmt.Errorf("a function around statements takes no parameters: give `%s`", m[1])
		}
		if s := jumps(list, true, false); s != nil {
			return nil, fmt.Errorf("the return at %s would then leave only the new function", c.at(f, s.Pos()))
		}
		first, ok := f.pgf.Cursor().FindNode(list[0])
		end, ok2 := f.pgf.Cursor().FindNode(list[len(list)-1])
		if ok && ok2 {
			if err := semadexBound(f.pgf, f.pkg.TypesInfo(), first, end); err != nil {
				return nil, err
			}
		}
		head, foot = with+"() {\n", "\n}()"
	}
	last := list[len(list)-1].End()
	// Keep a comment at the end of the line with its statement.
	for _, g := range f.pgf.File.Comments {
		if g.Pos() >= last && f.line(g.Pos()) == f.line(last) && strings.TrimSpace(f.source(last, g.Pos())) == "" {
			last = g.List[0].End()
			break
		}
	}
	f.replace(pos, pos, head)
	f.replace(last, last, foot)
	return c.changes()
}

// wrapper returns the body of a statement that only surrounds others.
func wrapper(s ast.Node) *ast.BlockStmt {
	switch s := s.(type) {
	case *ast.BlockStmt:
		return s
	case *ast.IfStmt:
		if s.Else == nil {
			return s.Body
		}
	case *ast.ForStmt:
		return s.Body
	case *ast.RangeStmt:
		return s.Body
	}
	return nil
}

func (c *changeSet) unwrap(f *changeFile, cur inspector.Cursor) ([]protocol.DocumentChange, error) {
	s := cur.Node().(ast.Stmt)
	body := wrapper(s)
	if body == nil {
		return nil, fmt.Errorf("nothing here can be unwrapped")
	}
	info := f.pkg.TypesInfo()
	before := ""
	gone := func(e ast.Expr) error {
		if e != nil && hasEffects(info, e) {
			return fmt.Errorf("`%s` would no longer run", f.source(e.Pos(), e.End()))
		}
		return nil
	}
	var err error
	loop := false
	switch s := s.(type) {
	case *ast.IfStmt:
		if s.Init != nil {
			before = f.source(s.Init.Pos(), s.Init.End()) + "\n"
		}
		err = gone(s.Cond)
	case *ast.ForStmt:
		loop = true
		if s.Init != nil {
			before = f.source(s.Init.Pos(), s.Init.End()) + "\n"
		}
		err = gone(s.Cond)
	case *ast.RangeStmt:
		loop = true
		err = gone(s.X)
	}
	if err != nil {
		return nil, err
	}
	if j := jumps(body.List, false, true); loop && j != nil {
		return nil, fmt.Errorf("`%s` at %s belongs to this loop", f.source(j.Pos(), j.End()), c.at(f, j.Pos()))
	}
	if next, ok := cur.NextSibling(); ok && next.ParentEdgeKind() == cur.ParentEdgeKind() && len(body.List) > 0 {
		last := body.List[len(body.List)-1]
		if b, ok := last.(*ast.BranchStmt); terminates(last) || ok && b.Tok != token.FALLTHROUGH {
			return nil, fmt.Errorf("what follows would never run, after `%s`", f.source(last.Pos(), last.End()))
		}
	}
	start, end := body.Lbrace+1, body.Rbrace
	for start < end && strings.ContainsAny(f.source(start, start+1), " \t\r\n") {
		start++
	}
	for start < end && strings.ContainsAny(f.source(end-1, end), " \t\r\n") {
		end--
	}
	f.replace(s.Pos(), start, before)
	f.replace(end, s.End(), "")
	return c.changes()
}

// statementRefactorings lists what can be done with the statements at a range.
func (f *changeFile) statementRefactorings(start, end token.Pos, add func(op, param, title string)) {
	if cur, ok := f.statementAt(start); ok {
		if call, _ := unhandled(f.pkg.TypesInfo(), cur.Node()); call != nil {
			qual := typesinternal.FileQualifier(f.pgf.File, f.pkg.Types())
			add(opHandle, f.onError(cur, qual), "Handle the error of "+f.source(call.Fun.Pos(), call.Fun.End())+"; give what to do, as in `return fmt.Errorf(\"reading: %w\", err)`")
		}
		if b := wrapper(cur.Node()); b != nil && len(b.List) > 0 {
			add(opUnwrap, "", "Take the code out of the statement around it")
		}
		conditionRefactorings(cur.Node(), add)
	}
	if len(f.statements(start, end)) > 0 {
		add(opSurround, "if true", "Surround with `if condition`, `for ...`, `func`, `go func` or `defer func`")
	}
}
