// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"slices"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/internal/typesinternal"
	"golang.org/x/tools/internal/versions"
)

// A change is a place where a variable gets another value, or could get one through its address.
type change struct {
	v       *types.Var
	at      ast.Node
	whole   bool // the variable itself is assigned to, not a part of it
	address bool // only its address is taken
}

// storage returns the variable that an expression is stored in: x for x.f and x[1] if x is a struct or
// an array, but nothing if the way leads through a pointer, a slice or a map.
func storage(info *types.Info, e ast.Expr) *types.Var {
	for {
		switch n := ast.Unparen(e).(type) {
		case *ast.Ident:
			v, _ := info.ObjectOf(n).(*types.Var)
			return v
		case *ast.SelectorExpr:
			sel := info.Selections[n]
			if sel == nil {
				v, _ := info.Uses[n.Sel].(*types.Var) // of another package
				return v
			}
			if toPointer(info.TypeOf(n.X)) || sel.Indirect() && len(sel.Index()) > 1 {
				return nil
			}
			e = n.X
		case *ast.IndexExpr:
			if t := info.TypeOf(n.X); t == nil || !is[*types.Array](t.Underlying()) {
				return nil
			}
			e = n.X
		default:
			return nil
		}
	}
}

// changes returns all places in some code where variables change.
func changes(info *types.Info, root ast.Node) (out []change) {
	add := func(e ast.Expr, at ast.Node, address bool) {
		if e == nil {
			return
		}
		if v := storage(info, e); v != nil && v.Name() != "_" {
			out = append(out, change{v, at, is[*ast.Ident](ast.Unparen(e)) && !address, address})
		}
	}
	ast.Inspect(root, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.AssignStmt:
			for _, l := range n.Lhs {
				add(l, n, false)
			}
		case *ast.IncDecStmt:
			add(n.X, n, false)
		case *ast.RangeStmt:
			add(n.Key, n, false)
			add(n.Value, n, false)
		case *ast.UnaryExpr:
			if n.Op == token.AND {
				add(n.X, n, true)
			}
		case *ast.SliceExpr:
			if t := info.TypeOf(n.X); t != nil && is[*types.Array](t.Underlying()) {
				add(n.X, n, true)
			}
		case *ast.SelectorExpr:
			// A method with a pointer for its receiver takes the address.
			sel := info.Selections[n]
			if sel == nil || sel.Kind() != types.MethodVal || toPointer(info.TypeOf(n.X)) || sel.Indirect() && len(sel.Index()) > 1 {
				return true
			}
			if recv := sel.Obj().(*types.Func).Signature().Recv(); recv != nil && toPointer(recv.Type()) {
				add(n.X, n, true)
			}
		}
		return true
	})
	return out
}

func toPointer(t types.Type) bool { return t != nil && is[*types.Pointer](t.Underlying()) }

func inside(n ast.Node, start, end token.Pos) bool { return start <= n.Pos() && n.End() <= end }

func hasDecl(v *types.Var, n ast.Node) bool { return n.Pos() <= v.Pos() && v.Pos() < n.End() }

// mentionsVar reports whether some code uses a variable.
func mentionsVar(info *types.Info, root ast.Node, v *types.Var) bool {
	found := false
	ast.Inspect(root, func(n ast.Node) bool {
		if id, ok := n.(*ast.Ident); ok && info.Uses[id] == v {
			found = true
		}
		return !found
	})
	return found
}

// A selected is a part of a function that is to become a function of its own. Variables from around it
// become parameters, so it gets copies: what it changes has to be given back wherever it is seen.
type selected struct {
	pgf        *parsego.File
	info       *types.Info
	outer      *ast.FuncDecl
	curOuter   inspector.Cursor
	first      inspector.Cursor
	start, end token.Pos
	changed    []change // in the selection
	elsewhere  []change // in the rest of the function
	unordered  bool     // goto can lead from after the selection to before it
}

func newSelected(pgf *parsego.File, info *types.Info, curOuter, first inspector.Cursor, start, end token.Pos) *selected {
	s := &selected{pgf: pgf, info: info, outer: curOuter.Node().(*ast.FuncDecl), curOuter: curOuter, first: first, start: start, end: end}
	for _, c := range changes(info, s.outer) {
		if hasDecl(c.v, c.at) {
			continue // declared there
		}
		if inside(c.at, start, end) || is[*ast.RangeStmt](c.at) && start <= c.at.Pos() && c.at.Pos() < end {
			s.changed = append(s.changed, c)
		} else {
			s.elsewhere = append(s.elsewhere, c)
		}
	}
	ast.Inspect(s.outer, func(n ast.Node) bool {
		if b, ok := n.(*ast.BranchStmt); ok && b.Tok == token.GOTO {
			s.unordered = true
		}
		return true
	})
	return s
}

// seen says how the variable from around the selection, which has to change in it, is looked at
// afterwards in a way that comes earlier in the text: in the next round of a loop, by a function
// written before, or as a result with a name. always is for what looks even if the function returns.
func (s *selected) seen(v *types.Var) (changed, seen, always bool) {
	changed = slices.ContainsFunc(s.changed, func(c change) bool { return c.v == v })
	if !changed {
		return false, false, false
	}
	uses := func(n ast.Node) bool {
		found := false
		ast.Inspect(n, func(n ast.Node) bool {
			if n == nil || inside(n, s.start, s.end) {
				return false
			}
			if id, ok := n.(*ast.Ident); ok && s.info.Uses[id] == v {
				found = true
			}
			return !found
		})
		return found
	}
	outside := func(n ast.Node) bool { return !hasDecl(v, n) }
	for c := range s.first.Enclosing((*ast.ForStmt)(nil), (*ast.RangeStmt)(nil), (*ast.FuncLit)(nil)) {
		switch n := c.Node().(type) {
		case *ast.ForStmt:
			// The selection itself looks at it too, unless it begins with giving it a value.
			seen = seen || outside(n.Body) && (uses(n) || s.reads(v))
		case *ast.RangeStmt:
			seen = seen || outside(n.Body) && (uses(n.Body) || s.reads(v))
		case *ast.FuncLit:
			always = always || outside(n)
		}
	}
	seen = seen || s.unordered && uses(s.outer)
	for c := range s.curOuter.Preorder((*ast.FuncLit)(nil)) {
		// A function that has the variable from the one around it.
		if n := c.Node(); !inside(n, s.start, s.end) && outside(n) && (n.End() <= s.start || s.end <= n.Pos()) && mentionsVar(s.info, n, v) {
			if n.Pos() < s.start {
				always = true
			}
		}
	}
	if slices.ContainsFunc(s.elsewhere, func(c change) bool {
		return c.v == v && c.address && !is[*ast.SelectorExpr](c.at) && c.at.Pos() < s.start
	}) {
		always = true
	}
	if named, deferred, bare := s.results(v); named {
		always = always || deferred
		seen = seen || bare
	}
	return changed, seen || always, always
}

// reads reports whether the selection looks at the variable before it gives it another value.
func (s *selected) reads(v *types.Var) bool {
	var first *ast.Ident
	for id, obj := range s.info.Uses {
		if obj == v && inside(id, s.start, s.end) && (first == nil || id.Pos() < first.Pos()) {
			first = id
		}
	}
	if first == nil {
		return false
	}
	// Only a statement of the selection itself is sure to run.
	for c, ok := s.first, true; ok && c.Node().Pos() < s.end; c, ok = c.NextSibling() {
		if a, isAssign := c.Node().(*ast.AssignStmt); isAssign && a.Tok != token.DEFINE && inside(first, a.Pos(), a.End()) {
			if a.Tok != token.ASSIGN || slices.ContainsFunc(a.Rhs, func(e ast.Expr) bool { return mentionsVar(s.info, e, v) }) {
				return true
			}
			return !slices.ContainsFunc(a.Lhs, func(e ast.Expr) bool { return ast.Unparen(e) == first })
		}
	}
	return true
}

// results reports whether the variable is a result with a name, and what looks at it then.
func (s *selected) results(v *types.Var) (named, deferred, bare bool) {
	typ, body := s.outer.Type, s.outer.Body
	for c := range s.first.Enclosing((*ast.FuncLit)(nil)) {
		lit := c.Node().(*ast.FuncLit)
		typ, body = lit.Type, lit.Body
		break
	}
	if typ.Results == nil {
		return false, false, false
	}
	for _, f := range typ.Results.List {
		named = named || slices.ContainsFunc(f.Names, func(id *ast.Ident) bool { return s.info.Defs[id] == v })
	}
	if !named {
		return false, false, false
	}
	ast.Inspect(body, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.DeferStmt:
			deferred = true
		case *ast.ReturnStmt:
			bare = bare || len(n.Results) == 0 && n.Pos() >= s.end
		}
		return true
	})
	return named, deferred, bare
}

// check returns why a variable from around the selection can't be a parameter.
func (s *selected) check(v *types.Var, later bool) error {
	line := func(n ast.Node) int { return s.pgf.Tok.Line(n.Pos()) }
	at := func(list []change) (change, bool) {
		i := slices.IndexFunc(list, func(c change) bool { return c.v == v })
		if i < 0 {
			return change{}, false
		}
		return list[i], true
	}
	if c, ok := at(s.changed); ok {
		if what := uncopyable(v.Type(), nil); what != "" {
			return fmt.Errorf("`%s` at line %d is a `%s`, which must not be copied, and the new function would get a copy; select more, down from its declaration", v.Name(), line(c.at), what)
		}
	}

	for c := range s.curOuter.Preorder((*ast.UnaryExpr)(nil), (*ast.SliceExpr)(nil)) {
		// A pointer to the variable, or a slice of an array, that goes somewhere else than into a call.
		i := slices.IndexFunc(s.changed, func(o change) bool { return o.at == c.Node() && o.v == v })
		if i < 0 {
			continue
		}
		whole := c.Node().Pos() == s.start && c.Node().End() == s.end
		if whole || later && c.ParentEdgeKind() != edge.CallExpr_Args && c.ParentEdgeKind() != edge.SelectorExpr_X && c.ParentEdgeKind() != edge.RangeStmt_X {
			return fmt.Errorf("`%s` at line %d leads to `%s` itself, and the new function would have a copy of it", types.ExprString(c.Node().(ast.Expr)), line(c.Node()), v.Name())
		}
	}

	// A function that shares the variable would no longer do so with the selection.
	for c := range s.curOuter.Preorder((*ast.FuncLit)(nil)) {
		lit := c.Node().(*ast.FuncLit)
		if !mentionsVar(s.info, lit, v) || hasDecl(v, lit) || lit.Pos() < s.start && s.end < lit.End() {
			continue
		}
		changed := slices.ContainsFunc(changes(s.info, lit.Body), func(c change) bool { return c.v == v })
		holders := s.holders(c)
		if inside(lit, s.start, s.end) {
			// It goes on after the selection ends.
			elsewhere := slices.ContainsFunc(s.elsewhere, func(c change) bool { return c.v == v && c.at.Pos() >= s.end })
			if (changed && later || elsewhere) && s.used(holders, s.end, s.outer.End(), nil) {
				return fmt.Errorf("the function at line %d uses `%s`, and so does what comes after the selection; both have to be in one function", line(lit), v.Name())
			}
			continue
		}
		_, here := at(s.changed)
		if lit.Pos() < s.start && (changed || here) && s.used(holders, s.start, s.end, v) {
			return fmt.Errorf("the function at line %d shares `%s` with the selection and is used in it; both have to be in one function", line(lit), v.Name())
		}
	}
	return nil
}

// holders returns the variables with which a function literal could be called, or waited for.
func (s *selected) holders(lit inspector.Cursor) (out []*types.Var) {
	add := func(e ast.Expr) {
		if id, ok := ast.Unparen(e).(*ast.Ident); ok {
			if v, ok := s.info.ObjectOf(id).(*types.Var); ok && v.Name() != "_" {
				out = append(out, v)
			}
		}
	}
	waited := false
	for c := lit; ; c = c.Parent() {
		switch n := c.Node().(type) {
		case *ast.DeferStmt:
			return nil
		case *ast.GoStmt:
			waited = true
		case *ast.AssignStmt:
			if c != lit && !s.within(lit, c, edge.CallExpr_Fun) {
				for _, l := range n.Lhs {
					add(l)
				}
			}
		case *ast.ValueSpec:
			for _, l := range n.Names {
				add(l)
			}
		case *ast.CallExpr:
			if sel, ok := ast.Unparen(n.Fun).(*ast.SelectorExpr); ok && c != lit {
				if t := s.info.TypeOf(sel.X); t != nil && hasMethod(t, "Wait") {
					add(sel.X)
				}
			}
		}
		if is[ast.Stmt](c.Node()) {
			break
		}
	}
	if waited {
		ast.Inspect(lit.Node(), func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok {
				if t := s.info.TypeOf(id); t != nil && (hasMethod(t, "Wait") || is[*types.Chan](t.Underlying())) {
					add(id)
				}
			}
			return true
		})
	}
	return out
}

// within reports whether the way from a node up to another goes through such an edge first.
func (s *selected) within(c, to inspector.Cursor, kind edge.Kind) bool {
	for ; c != to; c = c.Parent() {
		if !is[*ast.ParenExpr](c.Parent().Node()) {
			return c.ParentEdgeKind() == kind
		}
	}
	return false
}

// used reports whether some code uses one of the variables, and with v also that one.
func (s *selected) used(vars []*types.Var, start, end token.Pos, v *types.Var) bool {
	one, two := false, v == nil
	for id, obj := range s.info.Uses {
		if inside(id, start, end) {
			o, ok := obj.(*types.Var)
			one = one || ok && slices.Contains(vars, o)
			two = two || ok && o == v
		}
	}
	return one && two
}

func hasMethod(t types.Type, name string) bool {
	obj, _, _ := types.LookupFieldOrMethod(t, true, nil, name)
	return is[*types.Func](obj)
}

// uncopyable returns the type that forbids to copy a value, such as sync.Mutex, or "".
func uncopyable(t types.Type, seen []types.Type) string {
	if slices.Contains(seen, t) {
		return ""
	}
	seen = append(seen, t)
	switch u := t.Underlying().(type) {
	case *types.Struct:
		if named := types.Unalias(t); is[*types.Named](named) {
			if typesinternal.IsTypeNamed(named, "strings", "Builder") || hasMethod(t, "Lock") && hasMethod(t, "Unlock") {
				return types.TypeString(t, func(p *types.Package) string { return p.Name() })
			}
		}
		for f := range u.Fields() {
			if what := uncopyable(f.Type(), seen); what != "" {
				if f.Name() == "_" || what == "sync.noCopy" || what == "atomic.noCopy" {
					return types.TypeString(t, func(p *types.Package) string { return p.Name() })
				}
				return what
			}
		}
	case *types.Array:
		return uncopyable(u.Elem(), seen)
	}
	return ""
}

// evaluatedLater returns an error if a call of `go` or `defer` can't be replaced with the body of the
// function: Go works out the arguments at once, and the body would look at them when it runs.
func evaluatedLater(pgf *parsego.File, info *types.Info, call inspector.Cursor) error {
	word := "go"
	switch call.ParentEdgeKind() {
	case edge.GoStmt_Call:
	case edge.DeferStmt_Call:
		word = "defer"
	default:
		return nil
	}
	var body ast.Node
	for c := range call.Enclosing((*ast.FuncDecl)(nil)) {
		body = c.Node()
	}
	if body == nil {
		body = pgf.File
	}
	all := changes(info, body)
	old := versions.Before(versions.FileVersion(info, pgf.File), "go1.22") // loops had one variable for all rounds
	fixed := func(v *types.Var) bool {
		for _, c := range all {
			if c.v != v {
				continue
			}
			switch n := c.at.(type) {
			case *ast.AssignStmt:
				if n.Tok == token.DEFINE && hasDecl(v, n) && !(old && inLoopHeader(body, n)) {
					continue
				}
			case *ast.RangeStmt:
				if n.Tok == token.DEFINE && !old {
					continue
				}
			case *ast.IncDecStmt:
				if !old && inLoopHeader(body, n) {
					continue
				}
			case *ast.SelectorExpr, *ast.UnaryExpr:
				continue // most don't change it
			}
			return false
		}
		return true
	}
	var stays func(e ast.Expr) bool
	stays = func(e ast.Expr) bool {
		if tv := info.Types[e]; tv.Value != nil || tv.IsNil() || tv.IsType() || tv.IsBuiltin() {
			return true
		}
		switch e := e.(type) {
		case *ast.FuncLit:
			return true
		case *ast.ParenExpr:
			return stays(e.X)
		case *ast.Ident:
			v, ok := info.Uses[e].(*types.Var)
			return !ok || fixed(v)
		case *ast.SelectorExpr:
			sel := info.Selections[e]
			if sel == nil {
				v, ok := info.Uses[e.Sel].(*types.Var)
				return !ok || fixed(v)
			}
			assigned := false
			ast.Inspect(body, func(n ast.Node) bool {
				if a, ok := n.(*ast.AssignStmt); ok {
					for _, l := range a.Lhs {
						if s, ok := ast.Unparen(l).(*ast.SelectorExpr); ok && info.Uses[s.Sel] == sel.Obj() {
							assigned = true
						}
					}
				}
				return !assigned
			})
			return !assigned && stays(e.X)
		case *ast.UnaryExpr:
			if e.Op == token.AND {
				return stays(e.X) || storage(info, e.X) != nil
			}
			return e.Op != token.ARROW && stays(e.X)
		case *ast.BinaryExpr:
			return stays(e.X) && stays(e.Y)
		case *ast.CallExpr:
			return info.Types[e.Fun].IsType() && len(e.Args) == 1 && stays(e.Args[0])
		}
		return false
	}
	n := call.Node().(*ast.CallExpr)
	args := slices.Clone(n.Args)
	if sel, ok := ast.Unparen(n.Fun).(*ast.SelectorExpr); ok && info.Selections[sel] != nil {
		args = append(args, sel.X)
	}
	for _, a := range args {
		if !stays(a) {
			return fmt.Errorf("`%s` at line %d works out `%s` at once, and without the function it would happen when the call runs; put it into a variable of its own first", word, pgf.Tok.Line(n.Pos()), types.ExprString(a))
		}
	}
	return nil
}

func inLoopHeader(root ast.Node, stmt ast.Stmt) bool {
	found := false
	ast.Inspect(root, func(n ast.Node) bool {
		if f, ok := n.(*ast.ForStmt); ok && (f.Init == stmt || f.Post == stmt) {
			found = true
		}
		return !found
	})
	return found
}

// staysTheSame returns an error if an expression that is in several places may have another value in one
// of them than at pos. It doesn't look into the functions that are called in between.
func staysTheSame(pgf *parsego.File, info *types.Info, fn *ast.FuncDecl, pos token.Pos, all []inspector.Cursor) error {
	last := all[len(all)-1].Node()
	expr := all[0].Node().(ast.Expr)
	vars, fields := make(map[*types.Var]bool), make(map[*types.Var]bool)
	var elems []types.Type // of what the expression takes elements or the length
	ast.Inspect(expr, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.Ident:
			if v, ok := info.Uses[n].(*types.Var); ok {
				if v.IsField() {
					fields[v] = true
				} else {
					vars[v] = true
				}
			}
		case *ast.IndexExpr:
			elems = append(elems, info.TypeOf(n.X))
		case *ast.CallExpr:
			if id, ok := ast.Unparen(n.Fun).(*ast.Ident); ok && len(n.Args) == 1 && info.Types[id].IsBuiltin() {
				elems = append(elems, info.TypeOf(n.Args[0]))
			}
		}
		return true
	})
	holds := func(t types.Type) bool {
		return t != nil && slices.ContainsFunc(elems, func(e types.Type) bool { return e != nil && types.Identical(e, t) })
	}
	end := last.Pos()
	for _, c := range all {
		for loop := range c.Enclosing((*ast.ForStmt)(nil), (*ast.RangeStmt)(nil)) {
			if loop.Node().Pos() >= pos {
				end = max(end, loop.Node().End())
			}
		}
	}
	var err error
	found := func(what ast.Expr, at ast.Node) {
		if err == nil {
			err = fmt.Errorf("`%s` changes at line %d, after the place for the new variable, so `%s` could be something else by then", types.ExprString(what), pgf.Tok.Line(at.Pos()), types.ExprString(expr))
		}
	}
	written := func(e ast.Expr, at ast.Node, address bool) {
		if e == nil {
			return
		}
		if v := storage(info, e); vars[v] {
			found(e, at)
		}
		switch e := ast.Unparen(e).(type) {
		case *ast.SelectorExpr:
			if v, ok := info.Uses[e.Sel].(*types.Var); ok && fields[v] && !address {
				found(e, at)
			}
		case *ast.IndexExpr:
			if holds(info.TypeOf(e.X)) {
				found(e, at)
			}
		}
	}
	var look func(root ast.Node, everywhere bool)
	look = func(root ast.Node, everywhere bool) {
		ast.Inspect(root, func(n ast.Node) bool {
			if n == nil || !everywhere && (n.End() <= pos || end <= n.Pos()) && (len(all) == 1 || !containsLit(n)) {
				return false
			}
			if lit, ok := n.(*ast.FuncLit); ok && len(all) > 1 && !everywhere && !(lit.Pos() < pos && end <= lit.End()) {
				look(lit.Body, true)
				return false
			}
			if !everywhere && (n.Pos() < pos || end < n.End()) {
				return true
			}
			switch n := n.(type) {
			case *ast.AssignStmt:
				for _, l := range n.Lhs {
					if id, ok := l.(*ast.Ident); !ok || info.Defs[id] == nil {
						written(l, n, false)
					}
				}
			case *ast.IncDecStmt:
				written(n.X, n, false)
			case *ast.RangeStmt:
				if n.Tok == token.ASSIGN {
					written(n.Key, n, false)
					written(n.Value, n, false)
				}
			case *ast.UnaryExpr:
				if n.Op == token.AND {
					written(n.X, n, true)
				}
			case *ast.CallExpr:
				if id, ok := ast.Unparen(n.Fun).(*ast.Ident); ok && len(n.Args) > 0 && info.Types[id].IsBuiltin() {
					if (id.Name == "delete" || id.Name == "clear" || id.Name == "copy") && holds(info.TypeOf(n.Args[0])) {
						found(n.Args[0], n)
					}
				}
			}
			return true
		})
	}
	look(fn.Body, false)
	return err
}

func containsLit(root ast.Node) bool {
	found := false
	ast.Inspect(root, func(n ast.Node) bool {
		found = found || is[*ast.FuncLit](n)
		return !found
	})
	return found
}
