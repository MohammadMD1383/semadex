// Part of semadex, not of gopls. See engines/go/README.md.

// Package failed finds uses of a result that is nil because the call failed.
//
//	info, err := os.Stat(name)
//	if err != nil {
//		log.Print(info.Name()) // info is nil here
//	}
//
// It looks at functions one by one and knows of the others only what they return when they fail and
// which arguments they can't do without. So it finds less than a search through the whole program
// does, but what it says is nearly always right.
package failed

import (
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"slices"
	"strings"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/passes/ctrlflow"
	"golang.org/x/tools/go/analysis/passes/inspect"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/go/cfg"
	"golang.org/x/tools/go/types/typeutil"
)

var Analyzer = &analysis.Analyzer{
	Name: "failed",
	Doc: `report uses of results that are nil because the call failed

When a function returns an error, its other results are mostly nil. Using them where the error is
known to be there, or before anything looked at it, makes the program panic.`,
	Run:       run,
	Requires:  []*analysis.Analyzer{inspect.Analyzer, ctrlflow.Analyzer},
	FactTypes: []analysis.Fact{(*nils)(nil)},
}

// nils is what is known about a function.
type nils struct {
	Fails []int // results that are nil whenever the last one is an error, or false
	Needs []int // parameters that it uses first thing, so they can't be nil; -1 is the receiver
	Fine  bool  // it returns only an error, and that is nil if all went well
}

func (*nils) AFact() {}
func (n *nils) String() string {
	return fmt.Sprintf("fails%v needs%v fine:%v", n.Fails, n.Needs, n.Fine)
}

type checker struct {
	*analysis.Pass
	known map[*types.Func]*nils
	cfgs  *ctrlflow.CFGs
}

func run(pass *analysis.Pass) (any, error) {
	c := &checker{pass, make(map[*types.Func]*nils), pass.ResultOf[ctrlflow.Analyzer].(*ctrlflow.CFGs)}
	in := pass.ResultOf[inspect.Analyzer].(*inspector.Inspector)
	decls := make(map[*types.Func]*ast.FuncDecl)
	for n := range in.PreorderSeq((*ast.FuncDecl)(nil)) {
		if fn, ok := pass.TypesInfo.Defs[n.(*ast.FuncDecl).Name].(*types.Func); ok && n.(*ast.FuncDecl).Body != nil {
			decls[fn] = n.(*ast.FuncDecl)
			c.known[fn] = new(nils)
		}
	}
	// Functions that hand on what others return.
	for range 8 {
		changed := false
		for fn, d := range decls {
			now, old := c.about(fn, d), c.known[fn]
			if !slices.Equal(old.Fails, now.Fails) || !slices.Equal(old.Needs, now.Needs) || old.Fine != now.Fine {
				changed = true
				c.known[fn] = now
			}
		}
		if !changed {
			break
		}
	}
	for fn := range decls {
		if n := c.known[fn]; len(n.Fails)+len(n.Needs) > 0 || n.Fine {
			pass.ExportObjectFact(fn, n)
		}
	}
	for n := range in.PreorderSeq((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		if strings.HasSuffix(pass.Fset.Position(n.Pos()).Filename, "_test.go") {
			continue
		}
		switch n := n.(type) {
		case *ast.FuncDecl:
			if n.Body != nil {
				c.check(c.cfgs.FuncDecl(n))
			}
		case *ast.FuncLit:
			c.check(c.cfgs.FuncLit(n))
		}
	}
	return nil, nil
}

func (c *checker) nils(fn *types.Func) *nils {
	if n, ok := c.known[fn]; ok {
		return n
	}
	n := new(nils)
	if fn.Pkg() != c.Pkg {
		c.ImportObjectFact(fn, n)
	}
	c.known[fn] = n
	return n
}

// callee returns the function that is called, and whether its code can't be known because it is a
// method of an interface or a function in a variable.
func (c *checker) callee(call *ast.CallExpr) (fn *types.Func, open bool) {
	switch o := typeutil.Callee(c.TypesInfo, call).(type) {
	case *types.Func:
		o = o.Origin()
		recv := o.Signature().Recv()
		return o, recv != nil && types.IsInterface(recv.Type())
	case *types.Var:
		return nil, true
	}
	return nil, false
}

func (c *checker) variable(e ast.Expr) *types.Var {
	id, ok := ast.Unparen(e).(*ast.Ident)
	if !ok {
		return nil
	}
	v, _ := c.TypesInfo.ObjectOf(id).(*types.Var)
	return v
}

func (c *checker) isNil(e ast.Expr) bool { return c.TypesInfo.Types[ast.Unparen(e)].IsNil() }

func isError(t types.Type) bool { return types.Identical(t, types.Universe.Lookup("error").Type()) }

func isBool(t types.Type) bool { return types.Identical(t.Underlying(), types.Typ[types.Bool]) }

// pointer reports whether using a nil of the type panics. That of a type parameter may be anything.
func pointer(t types.Type) bool {
	if _, ok := types.Unalias(t).(*types.TypeParam); ok || isError(t) {
		return false
	}
	switch t.Underlying().(type) {
	case *types.Pointer, *types.Interface:
		return true
	}
	return false
}

// about finds out what a function returns when it fails, and what it needs.
func (c *checker) about(fn *types.Func, d *ast.FuncDecl) *nils {
	out := new(nils)
	sig := fn.Signature()
	results := sig.Results()
	if last := results.Len() - 1; last == 0 && isError(results.At(0).Type()) {
		for ret := range returns(d.Body) {
			out.Fine = out.Fine || len(ret.Results) == 1 && c.isNil(ret.Results[0])
		}
	} else if last > 0 && (isError(results.At(last).Type()) || isBool(results.At(last).Type())) {
		for i := range last {
			if pointer(results.At(i).Type()) && c.failsWithNil(d, i, last) {
				out.Fails = append(out.Fails, i)
			}
		}
	}
	g := c.cfgs.FuncDecl(d)
	if g == nil || len(g.Blocks) == 0 {
		return out
	}
	needs := func(at int, p *types.Var) {
		if p == nil || p.Name() == "" || p.Name() == "_" || !pointer(p.Type()) {
			return
		}
		found := false
		w := &walk{checker: c, v: p, found: func(ast.Node, state) { found = true }}
		s := unchecked
		for b := g.Blocks[0]; !found && s != done; b = b.Succs[0] {
			for _, n := range b.Nodes {
				if s = w.visit(n, s); s == done {
					break
				}
			}
			if len(b.Succs) != 1 || b.Succs[0].Index <= b.Index {
				break
			}
		}
		if found {
			out.Needs = append(out.Needs, at)
		}
	}
	needs(-1, sig.Recv())
	for i := range sig.Params().Len() {
		if !sig.Variadic() || i < sig.Params().Len()-1 {
			needs(i, sig.Params().At(i))
		}
	}
	return out
}

func returns(body *ast.BlockStmt) func(func(*ast.ReturnStmt) bool) {
	return func(yield func(*ast.ReturnStmt) bool) {
		more := true
		ast.Inspect(body, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.FuncLit:
				return false
			case *ast.ReturnStmt:
				more = more && yield(n)
			}
			return more
		})
	}
}

// failsWithNil reports whether a result is nil in every return with an error.
func (c *checker) failsWithNil(d *ast.FuncDecl, i, last int) bool {
	body := d.Body
	g := c.cfgs.FuncDecl(d)
	fails := false
	like := func(call *ast.CallExpr) bool {
		fn, open := c.callee(call)
		results, ok := c.TypesInfo.TypeOf(call).(*types.Tuple)
		if !ok || results.Len() != last+1 {
			return false // this doesn't compile
		}
		return open && isError(results.At(last).Type()) || fn != nil && slices.Contains(c.nils(fn).Fails, i)
	}
	for ret := range returns(body) {
		switch len(ret.Results) {
		case last + 1:
			e := ast.Unparen(ret.Results[last])
			if id, ok := e.(*ast.Ident); ok && id.Name == "true" || c.isNil(e) {
				continue
			}
			if !c.isNil(ret.Results[i]) {
				v, err := c.variable(ret.Results[i]), c.variable(e)
				call := c.together(body, v, err, i)
				if (call == nil || !like(call)) && !c.pairedAt(g, ret, v, err, i, like) {
					return false
				}
			}
		case 1:
			call, ok := ast.Unparen(ret.Results[0]).(*ast.CallExpr)
			if !ok || !like(call) {
				return false
			}
		default:
			return false
		}
		fails = true
	}
	return fails
}

// pairedAt reports whether on every live CFG path reaching ret, (v, err) last came together from a
// call satisfying like without either variable being separately reassigned or mutated.
func (c *checker) pairedAt(g *cfg.CFG, ret *ast.ReturnStmt, v, err *types.Var, i int, like func(*ast.CallExpr) bool) bool {
	if g == nil || len(g.Blocks) == 0 || v == nil || err == nil {
		return false
	}
	var retBlock *cfg.Block
	for _, b := range g.Blocks {
		if slices.Contains(b.Nodes, ast.Node(ret)) {
			retBlock = b
			break
		}
	}
	if retBlock == nil {
		return false
	}
	if !retBlock.Live {
		return true
	}
	preds := make([][]*cfg.Block, len(g.Blocks))
	for _, b := range g.Blocks {
		if !b.Live {
			continue
		}
		for _, s := range b.Succs {
			if s.Live {
				preds[int(s.Index)] = append(preds[int(s.Index)], b)
			}
		}
	}
	touches := func(node ast.Node) bool {
		bad := false
		ast.Inspect(node, func(n ast.Node) bool {
			if bad {
				return false
			}
			switch n := n.(type) {
			case *ast.UnaryExpr:
				if n.Op == token.AND {
					o := c.variable(n.X)
					if o == v || o == err {
						bad = true
						return false
					}
				}
			case *ast.FuncLit:
				ast.Inspect(n.Body, func(inner ast.Node) bool {
					if a, ok := inner.(*ast.AssignStmt); ok {
						if slices.ContainsFunc(a.Lhs, func(e ast.Expr) bool { o := c.variable(e); return o == v || o == err }) {
							bad = true
							return false
						}
					}
					return !bad
				})
				return false
			}
			return true
		})
		return bad
	}
	stepNode := func(node ast.Node, s bool) bool {
		if touches(node) {
			s = false
		}
		switch n := node.(type) {
		case *ast.AssignStmt:
			if slices.ContainsFunc(n.Lhs, func(e ast.Expr) bool { o := c.variable(e); return o == v || o == err }) {
				if len(n.Rhs) == 1 && i < len(n.Lhs) && c.variable(n.Lhs[i]) == v && c.variable(n.Lhs[len(n.Lhs)-1]) == err {
					call, _ := ast.Unparen(n.Rhs[0]).(*ast.CallExpr)
					return call != nil && like(call)
				}
				return false
			}
		case *ast.ValueSpec:
			if slices.ContainsFunc(n.Names, func(id *ast.Ident) bool { o := c.variable(id); return o == v || o == err }) {
				if len(n.Values) == 1 && i < len(n.Names) && c.variable(n.Names[i]) == v && c.variable(n.Names[len(n.Names)-1]) == err {
					call, _ := ast.Unparen(n.Values[0]).(*ast.CallExpr)
					return call != nil && like(call)
				}
				return false
			}
		}
		return s
	}
	in := make([]bool, len(g.Blocks))
	out := make([]bool, len(g.Blocks))
	for idx, b := range g.Blocks {
		if b.Live && idx != 0 {
			in[idx] = true
			out[idx] = true
		}
	}
	for {
		changed := false
		for idx, b := range g.Blocks {
			if !b.Live {
				continue
			}
			cur := false
			if idx > 0 && len(preds[idx]) > 0 {
				cur = true
				for _, p := range preds[idx] {
					if !out[int(p.Index)] {
						cur = false
						break
					}
				}
			}
			if cur != in[idx] {
				in[idx] = cur
				changed = true
			}
			s := cur
			for _, node := range b.Nodes {
				s = stepNode(node, s)
			}
			if s != out[idx] {
				out[idx] = s
				changed = true
			}
		}
		if !changed {
			break
		}
	}
	s := in[int(retBlock.Index)]
	for _, node := range retBlock.Nodes {
		if node == ret {
			return s
		}
		s = stepNode(node, s)
	}
	return false
}

// together returns the call that gave both variables their only values.
func (c *checker) together(body *ast.BlockStmt, v, err *types.Var, i int) *ast.CallExpr {
	if v == nil || err == nil {
		return nil
	}
	var call *ast.CallExpr
	n := 0
	ast.Inspect(body, func(node ast.Node) bool {
		a, ok := node.(*ast.AssignStmt)
		if !ok || !slices.ContainsFunc(a.Lhs, func(e ast.Expr) bool { o := c.variable(e); return o == v || o == err }) {
			return true
		}
		n++
		if len(a.Rhs) == 1 && i < len(a.Lhs) && c.variable(a.Lhs[i]) == v && c.variable(a.Lhs[len(a.Lhs)-1]) == err {
			call, _ = ast.Unparen(a.Rhs[0]).(*ast.CallExpr)
		}
		return true
	})
	if n != 1 {
		return nil
	}
	return call
}

// A state is what is known of the error, or of the bool, that came with a value.
type state int

const (
	unchecked state = iota // nothing looked at it
	failed                 // there is an error
	done                   // there is none, or nobody can tell
)

func join(a, b state) state {
	if a == b {
		return a
	}
	return done
}

// A walk follows one variable.
type walk struct {
	*checker
	v     *types.Var // the value
	err   *types.Var // nil if none came with it, or once it has another value
	found func(ast.Node, state)
}

// visit goes through a statement or expression in the order of its evaluation.
func (w *walk) visit(n ast.Node, s state) state {
	if s == done || n == nil {
		return done
	}
	switch n := n.(type) {
	case *ast.FuncLit:
		if w.mentions(n, w.v) || w.err != nil && w.mentions(n, w.err) {
			return done // it may run at any time
		}
		return s
	case *ast.Ident:
		if o := w.TypesInfo.Uses[n]; o != nil && w.err != nil && o == w.err && s == unchecked {
			return done // passed on
		}
		return s
	case *ast.ParenExpr:
		return w.visit(n.X, s)
	case *ast.UnaryExpr:
		if n.Op == token.AND && (w.is(n.X) || w.isErr(n.X)) {
			return done
		}
		if n.Op == token.NOT {
			return join(w.refine(n, s))
		}
		return w.visit(n.X, s)
	case *ast.BinaryExpr:
		switch n.Op {
		case token.LAND, token.LOR, token.EQL, token.NEQ:
			return join(w.refine(n, s))
		}
		return w.visit(n.Y, w.visit(n.X, s))
	case *ast.StarExpr:
		if w.is(n.X) {
			return w.report(n, s)
		}
		return w.visit(n.X, s)
	case *ast.SelectorExpr:
		if w.is(n.X) && w.uses(n) {
			return w.report(n, s)
		}
		return w.visit(n.X, s)
	case *ast.CallExpr:
		return w.call(n, s)
	case *ast.KeyValueExpr:
		return w.visit(n.Value, s)
	case *ast.AssignStmt:
		for _, e := range n.Rhs {
			s = w.visit(e, s)
			if w.is(e) {
				s = done // it has another name now
			}
		}
		for _, e := range n.Lhs {
			switch {
			case w.is(e):
				return done
			case w.isErr(e):
				w.err = nil
			default:
				if _, ok := e.(*ast.Ident); !ok {
					s = w.visit(e, s)
				}
			}
		}
		return s
	case *ast.DeferStmt:
		return w.visit(n.Call, s)
	case *ast.GoStmt:
		return w.visit(n.Call, s)
	}
	for m := range children(n) {
		s = w.visit(m, s)
	}
	return s
}

func children(n ast.Node) func(func(ast.Node) bool) {
	return func(yield func(ast.Node) bool) {
		more := true
		ast.Inspect(n, func(m ast.Node) bool {
			if m == n {
				return true
			}
			if m != nil && more {
				more = yield(m)
			}
			return false
		})
	}
}

func (w *walk) is(e ast.Expr) bool { return w.variable(e) == w.v }

func (w *walk) isErr(e ast.Expr) bool { return w.err != nil && w.variable(e) == w.err }

func (w *walk) mentions(n ast.Node, v *types.Var) bool {
	found := false
	ast.Inspect(n, func(n ast.Node) bool {
		id, ok := n.(*ast.Ident)
		found = found || ok && w.TypesInfo.Uses[id] == v
		return !found
	})
	return found
}

func (w *walk) report(n ast.Node, s state) state {
	w.found(n, s)
	return done
}

// uses reports whether a field or method of the variable needs more than a nil.
func (w *walk) uses(n *ast.SelectorExpr) bool {
	sel := w.TypesInfo.Selections[n]
	if sel == nil {
		return false
	}
	if types.IsInterface(w.v.Type()) || sel.Kind() == types.FieldVal || len(sel.Index()) > 1 {
		return true
	}
	fn, ok := sel.Obj().(*types.Func)
	if !ok {
		return false
	}
	fn = fn.Origin()
	if _, ok := types.Unalias(fn.Signature().Recv().Type()).(*types.Pointer); !ok {
		return true // it copies the value
	}
	return slices.Contains(w.nils(fn).Needs, -1)
}

func (w *walk) call(n *ast.CallExpr, s state) state {
	s = w.visit(n.Fun, s)
	fn, open := w.callee(n)
	leaves := false
	for i, arg := range n.Args {
		if s != done && w.is(arg) {
			if fn != nil && !open && slices.Contains(w.nils(fn).Needs, i) {
				return w.report(arg, s)
			}
			return done // it may look, or keep it
		}
		leaves = leaves || w.isErr(arg)
		s = w.visit(arg, s)
	}
	if s == failed {
		// Code that can't be read may end the program, or the test.
		name := ""
		switch f := ast.Unparen(n.Fun).(type) {
		case *ast.Ident:
			name = f.Name
		case *ast.SelectorExpr:
			name = f.Sel.Name
		}
		for _, end := range []string{"Fatal", "Panic", "Skip", "FailNow", "Exit", "Abort", "Throw"} {
			if open && leaves || strings.HasPrefix(strings.ToLower(name), strings.ToLower(end)) {
				return done
			}
		}
	}
	return s
}

// refine goes through a condition, and returns what is known if it holds and if it doesn't.
func (w *walk) refine(e ast.Expr, s state) (holds, not state) {
	if s == done {
		return done, done
	}
	otherwise := func() state { // it looked at the error, but only in part
		if s == failed {
			return failed
		}
		return done
	}
	switch e := ast.Unparen(e).(type) {
	case *ast.Ident:
		if w.isErr(e) { // ok
			return done, failed
		}
	case *ast.UnaryExpr:
		if e.Op == token.NOT {
			holds, not = w.refine(e.X, s)
			return not, holds
		}
	case *ast.BinaryExpr:
		switch e.Op {
		case token.LAND:
			yes, no := w.refine(e.X, s)
			holds, not = w.refine(e.Y, yes)
			return holds, join(no, not)
		case token.LOR:
			yes, no := w.refine(e.X, s)
			holds, not = w.refine(e.Y, no)
			return join(yes, holds), not
		case token.EQL, token.NEQ:
			x, y := e.X, e.Y
			if w.is(y) || w.isErr(y) {
				x, y = y, x
			}
			switch {
			case w.is(x):
				return done, done
			case w.isErr(x) && w.isNil(y):
				holds, not = done, failed
			case w.isErr(x) && w.variable(y) == nil: // err == io.EOF is no variable of this function
				holds, not = failed, otherwise()
			case w.isErr(x):
				holds, not = otherwise(), otherwise()
			default:
				s = w.visit(y, w.visit(x, s))
				return s, s
			}
			if e.Op == token.NEQ {
				return not, holds
			}
			return holds, not
		}
	case *ast.CallExpr:
		if fn, _ := w.callee(e); fn != nil && fn.Pkg() != nil && len(e.Args) > 0 && w.isErr(e.Args[0]) {
			switch path, name := fn.Pkg().Path(), fn.Name(); {
			case path == "errors" && (name == "Is" || name == "As"), path == "os" && strings.HasPrefix(name, "Is"):
				return failed, otherwise()
			}
		}
	}
	s = w.visit(e, s)
	return s, s
}

// check looks at every call in a function that can fail.
func (c *checker) check(g *cfg.CFG) {
	if g == nil {
		return
	}
	for _, b := range g.Blocks {
		if !b.Live {
			continue
		}
		for i, n := range b.Nodes {
			var lhs, rhs []ast.Expr
			switch n := n.(type) {
			case *ast.AssignStmt:
				lhs, rhs = n.Lhs, n.Rhs
			case *ast.ValueSpec:
				for _, id := range n.Names {
					lhs = append(lhs, id)
				}
				rhs = n.Values
			}
			if len(rhs) == 1 && len(lhs) > 0 {
				c.assigned(b, b.Nodes[i+1:], lhs, ast.Unparen(rhs[0]))
			}
		}
	}
}

func (c *checker) assigned(b *cfg.Block, rest []ast.Node, lhs []ast.Expr, from ast.Expr) {
	last := c.variable(lhs[len(lhs)-1])
	if last == nil || last.Name() == "_" || !isError(last.Type()) && !isBool(last.Type()) {
		return
	}
	call, isCall := from.(*ast.CallExpr)
	var fn *types.Func
	open := false
	what := types.ExprString(from)
	if isCall {
		fn, open = c.callee(call)
		what = types.ExprString(call.Fun)
	}
	line := func(n ast.Node) int { return c.Fset.Position(n.Pos()).Line }
	if len(lhs) == 1 {
		// err := f(); err.Error()
		if isCall && isError(last.Type()) && fn != nil && !open && c.nils(fn).Fine {
			c.follow(b, rest, &walk{checker: c, v: last}, func(n ast.Node, _ state) {
				c.ReportRangef(n, "%s is nil here if all went well in %s, line %d", last.Name(), what, line(from))
			})
		}
		return
	}
	for i, e := range lhs[:len(lhs)-1] {
		v := c.variable(e)
		if v == nil || v.Name() == "_" || !pointer(v.Type()) {
			continue
		}
		certain := !isCall // v, ok := m[k]
		if isCall {
			certain = fn != nil && !open && slices.Contains(c.nils(fn).Fails, i)
			if !certain && !(open && isError(last.Type())) {
				continue
			}
		}
		c.follow(b, rest, &walk{checker: c, v: v, err: last}, func(n ast.Node, s state) {
			switch {
			case s == failed && isError(last.Type()):
				c.ReportRangef(n, "%s is nil here, because %s in line %d returned an error", v.Name(), what, line(from))
			case s == failed:
				c.ReportRangef(n, "%s is nil here, because %s is false", v.Name(), last.Name())
			case isError(last.Type()) && !(fn != nil && fn.Pkg() != nil && fn.Pkg().Path() == "net/http"): // vet knows those
				c.ReportRangef(n, "%s is nil here if %s in line %d failed, and nothing has looked at %s yet", v.Name(), what, line(from), last.Name())
			}
		})
	}
}

// follow walks all ways through the function from an assignment on, and reports the first use.
func (c *checker) follow(b *cfg.Block, rest []ast.Node, w *walk, report func(ast.Node, state)) {
	type at struct {
		b   *cfg.Block
		s   state
		err bool
	}
	seen := make(map[at]bool)
	reported := false
	w.found = func(n ast.Node, s state) {
		if !reported {
			report(n, s)
		}
		reported = true
	}
	err := w.err
	var run func(b *cfg.Block, nodes []ast.Node, s state)
	run = func(b *cfg.Block, nodes []ast.Node, s state) {
		next := [2]state{s, s}
		for i, n := range nodes {
			if cond, ok := n.(ast.Expr); ok && i == len(nodes)-1 && len(b.Succs) == 2 && isCond(b, cond) {
				next[0], next[1] = w.refine(cond, s)
				s = join(next[0], next[1])
				break
			}
			s = w.visit(n, s)
			next = [2]state{s, s}
			if s == done {
				return
			}
		}
		had := w.err
		for i, succ := range b.Succs {
			s := next[min(i, 1)]
			if k := (at{succ, s, had != nil}); s != done && !seen[k] && !reported {
				seen[k] = true
				w.err = had
				run(succ, succ.Nodes, s)
			}
		}
	}
	run(b, rest, unchecked)
	w.err = err
}

// isCond reports whether the block ends in a condition, and not in the values of a switch.
func isCond(b *cfg.Block, e ast.Expr) bool {
	switch s := b.Succs[0].Stmt.(type) {
	case *ast.IfStmt:
		return s.Cond == e
	case *ast.ForStmt:
		return s.Cond == e
	}
	return false
}
