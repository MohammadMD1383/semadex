// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"slices"
	"strings"
	"unicode"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/protocol"
)

// Refactorings of conditions: the opposite of a yes or no, if and switch, one if and two.

const (
	opInvert   = "refactor.rewrite.invertBoolean"
	opToSwitch = "refactor.rewrite.ifToSwitch"
	opToIf     = "refactor.rewrite.switchToIf"
	opMergeIf  = "refactor.rewrite.mergeIf"
	opSplitIf  = "refactor.rewrite.splitIf"
)

func isBool(t types.Type) bool {
	b, ok := types.Unalias(t).(*types.Basic)
	return ok && b.Kind() == types.Bool
}

// opposite proposes a name for the opposite.
func opposite(name string) string {
	for _, p := range [][2]string{{"is", "isNot"}, {"has", "hasNo"}, {"can", "cannot"}, {"enable", "disable"}, {"enabled", "disabled"}, {"show", "hide"},
		{"visible", "hidden"}, {"valid", "invalid"}, {"empty", "nonEmpty"}, {"ok", "failed"}, {"found", "missing"}, {"include", "exclude"}, {"allow", "deny"}} {
		for _, p := range [][2]string{{p[1], p[0]}, p} {
			for _, up := range []bool{false, true} {
				from, to := p[0], p[1]
				if up {
					from, to = withFirst(from, unicode.ToUpper), withFirst(to, unicode.ToUpper)
				}
				rest, ok := strings.CutPrefix(name, from)
				if ok && (rest == "" || rest[0] >= 'A' && rest[0] <= 'Z') {
					return to + rest
				}
			}
		}
	}
	if rest, ok := strings.CutPrefix(name, "not"); ok && rest != "" && rest[0] >= 'A' && rest[0] <= 'Z' {
		return withFirst(rest, unicode.ToLower)
	}
	if rest, ok := strings.CutPrefix(name, "Not"); ok && rest != "" && rest[0] >= 'A' && rest[0] <= 'Z' {
		return rest
	}
	if token.IsExported(name) {
		return "Not" + name
	}
	return "not" + withFirst(name, unicode.ToUpper)
}

// invertible reports whether a declaration is a yes or no that can be turned around.
func invertible(f *changeFile, cur inspector.Cursor, obj types.Object) bool {
	switch obj := obj.(type) {
	case *types.Func:
		sig := obj.Signature()
		return cur.ParentEdgeKind() == edge.FuncDecl_Name && cur.Parent().Node().(*ast.FuncDecl).Body != nil &&
			sig.Results().Len() == 1 && isBool(sig.Results().At(0).Type()) && !(isTest(f.pgf.URI) && isTestFunction(obj.Name()))
	case *types.Var:
		if obj.Kind() != types.LocalVar && obj.Kind() != types.PackageVar || !isBool(obj.Type()) {
			return false
		}
		return cur.ParentEdgeKind() == edge.ValueSpec_Names || cur.ParentEdgeKind() == edge.AssignStmt_Lhs
	}
	return false
}

// A turner writes the opposite of expressions.
type turner struct {
	name  string              // the new one
	plain map[*ast.Ident]bool // uses that only get the new name, as what is around them turns too
	uses  map[*ast.Ident]bool
}

// use returns the identifier in a use of what turns: x, p.x, f(a) or v.f(a).
func (t *turner) use(e ast.Expr) *ast.Ident {
	e = ast.Unparen(e)
	if call, ok := e.(*ast.CallExpr); ok {
		e = ast.Unparen(call.Fun)
	}
	switch x := e.(type) {
	case *ast.IndexExpr:
		e = x.X
	case *ast.IndexListExpr:
		e = x.X
	}
	if sel, ok := e.(*ast.SelectorExpr); ok {
		e = sel.Sel
	}
	if id, ok := e.(*ast.Ident); ok && t.uses[id] {
		return id
	}
	return nil
}

// turn makes a value its opposite.
func (t *turner) turn(f *changeFile, e ast.Expr) {
	e = ast.Unparen(e)
	if id := t.use(e); id != nil {
		t.plain[id] = true
		return
	}
	info := f.pkg.TypesInfo()
	switch x := e.(type) {
	case *ast.Ident:
		if b, ok := info.Uses[x].(*types.Const); ok && b.Parent() == types.Universe {
			f.replace(x.Pos(), x.End(), map[string]string{"true": "false", "false": "true"}[x.Name])
			return
		}
	case *ast.UnaryExpr:
		if x.Op == token.NOT {
			if id := t.use(x.X); id != nil {
				t.plain[id] = true // both signs turn, so this one stays
				return
			}
			f.replace(x.OpPos, x.OpPos+1, "")
			return
		}
	case *ast.BinaryExpr:
		op := map[token.Token]string{token.EQL: "!=", token.NEQ: "==", token.LSS: ">=", token.GEQ: "<", token.GTR: "<=", token.LEQ: ">"}[x.Op]
		b, ok := info.TypeOf(x.X).Underlying().(*types.Basic)
		if op != "" && (x.Op == token.EQL || x.Op == token.NEQ || ok && b.Info()&types.IsFloat == 0) { // NaN is neither
			f.replace(x.OpPos, x.OpPos+token.Pos(len(x.Op.String())), op)
			return
		}
		f.replace(x.Pos(), x.Pos(), "!(")
		f.replace(x.End(), x.End(), ")")
		return
	}
	f.replace(e.Pos(), e.Pos(), "!")
}

// invert gives a function or variable the opposite meaning and name.
func (c *changeSet) invert(f *changeFile, cur inspector.Cursor, id *ast.Ident, name string) ([]protocol.DocumentChange, error) {
	info := f.pkg.TypesInfo()
	obj := info.Defs[id]
	if !invertible(f, cur, obj) {
		return nil, fmt.Errorf("`%s` is not a function or variable that is true or false", id.Name)
	}
	if !identifier.MatchString(name) || token.IsKeyword(name) {
		return nil, fmt.Errorf("`%s` is not a name", name)
	}
	if token.IsExported(name) != id.IsExported() {
		return nil, fmt.Errorf("`%s` and `%s` differ in whether other packages see them", id.Name, name)
	}
	t := &turner{name, make(map[*ast.Ident]bool), make(map[*ast.Ident]bool)}
	type place struct {
		f     *changeFile
		id    *ast.Ident
		outer inspector.Cursor // the whole value
	}
	var places []place
	if fn, ok := obj.(*types.Func); ok {
		loc, err := f.pgf.NodeLocation(id)
		if err != nil {
			return nil, err
		}
		d, _ := funcDeclAt(f, loc.Range)
		if fn.Signature().Recv() == nil {
			if o := f.pkg.Types().Scope().Lookup(name); o != nil && name != id.Name {
				return nil, fmt.Errorf("`%s` exists already in this package", name)
			}
		} else if o, _, _ := types.LookupFieldOrMethod(fn.Signature().Recv().Type(), true, f.pkg.Types(), name); o != nil && name != id.Name {
			return nil, fmt.Errorf("the type has a `%s` already", name)
		}
		uses, err := c.functionUses(d)
		if err != nil {
			return nil, err
		}
		for _, u := range uses {
			if u.call == nil {
				return nil, fmt.Errorf("%s uses `%s` as a value, which can't be turned around", c.at(u.f, u.id.Pos()), id.Name)
			}
			outer := u.outer.Parent()
			if k := outer.ParentEdgeKind(); k == edge.GoStmt_Call || k == edge.DeferStmt_Call || k == edge.ExprStmt_X {
				t.plain[u.id] = true
			}
			t.uses[u.id] = true
			places = append(places, place{u.f, u.id, outer})
		}
		body := cur.Parent().Child(d.body)
		for ret := range body.Preorder((*ast.ReturnStmt)(nil)) {
			inner := false
			for lit := range ret.Enclosing((*ast.FuncLit)(nil)) {
				inner = inner || lit.Node().Pos() > d.body.Pos()
			}
			if inner {
				continue
			}
			r := ret.Node().(*ast.ReturnStmt)
			if len(r.Results) == 0 {
				return nil, fmt.Errorf("the return at %s doesn't say what it returns; write the value there first", c.at(f, r.Pos()))
			}
			t.turn(f, r.Results[0])
		}
		if v := fn.Signature().Results().At(0); v.Name() != "" && v.Name() != "_" {
			for _, o := range info.Uses {
				if o == v {
					return nil, fmt.Errorf("the function uses its result `%s` by name; return the value instead first", v.Name())
				}
			}
		}
	} else {
		loc, err := f.pgf.NodeLocation(id)
		if err != nil {
			return nil, err
		}
		if err := c.inTemplate(fmt.Sprintf("a template uses `%s`,", id.Name), loc); err != nil {
			return nil, err
		}
		fh, err := c.snapshot.ReadFile(c.ctx, loc.URI)
		if err != nil {
			return nil, err
		}
		refs, err := References(c.ctx, c.snapshot, fh, loc.Range, false)
		if err != nil {
			return nil, err
		}
		var uris []protocol.DocumentURI
		for _, r := range refs {
			uris = append(uris, r.URI)
		}
		if err := c.load(uris); err != nil {
			return nil, err
		}
		if obj.Parent() == f.pkg.Types().Scope() && name != id.Name {
			if o := obj.Parent().Lookup(name); o != nil {
				return nil, fmt.Errorf("`%s` exists already in this package", name)
			}
		}
		for _, r := range refs {
			g, err := c.file(r.URI)
			if err != nil {
				return nil, err
			}
			at, use, ok := g.identAt(r.Range)
			if !ok {
				return nil, fmt.Errorf("%s:%d uses `%s` in a way that can't be changed", c.show(r.URI), r.Range.Start.Line+1, id.Name)
			}
			if use == id || g.pkg.TypesInfo().Uses[use] == nil {
				continue
			}
			if at.ParentEdgeKind() == edge.SelectorExpr_Sel {
				at = at.Parent()
			}
			t.uses[use] = true
			places = append(places, place{g, use, at})
		}
		assigned := func(g *changeFile, at inspector.Cursor) error {
			s := at.Parent().Node().(*ast.AssignStmt)
			if len(s.Lhs) != len(s.Rhs) {
				return fmt.Errorf("%s sets it to one of several results, which has no opposite there", c.at(g, s.Pos()))
			}
			_, i := at.ParentEdge()
			t.turn(g, s.Rhs[i])
			return nil
		}
		if cur.ParentEdgeKind() == edge.AssignStmt_Lhs {
			if err := assigned(f, cur); err != nil {
				return nil, err
			}
		} else {
			spec := cur.Parent().Node().(*ast.ValueSpec)
			switch _, i := cur.ParentEdge(); {
			case len(spec.Values) == len(spec.Names):
				t.turn(f, spec.Values[i])
			case len(spec.Values) == 0 && len(spec.Names) == 1:
				f.replace(spec.End(), spec.End(), " = true")
			case len(spec.Values) == 0:
				return nil, fmt.Errorf("it starts as false, together with others at %s; declare it alone first", c.at(f, spec.Pos()))
			default:
				return nil, fmt.Errorf("%s sets it to one of several results, which has no opposite there", c.at(f, spec.Pos()))
			}
		}
		for _, p := range places {
			switch p.outer.ParentEdgeKind() {
			case edge.UnaryExpr_X:
				if p.outer.Parent().Node().(*ast.UnaryExpr).Op == token.AND {
					return nil, fmt.Errorf("%s takes its address, so it can change where nobody sees it", c.at(p.f, p.id.Pos()))
				}
			case edge.RangeStmt_Key, edge.RangeStmt_Value:
				return nil, fmt.Errorf("%s sets it in a loop", c.at(p.f, p.id.Pos()))
			case edge.AssignStmt_Lhs:
				t.plain[p.id] = true
				if err := assigned(p.f, p.outer); err != nil {
					return nil, err
				}
			}
		}
	}
	// A name must mean the same where it is used.
	if name != id.Name {
		for _, p := range places {
			if is[*ast.SelectorExpr](p.outer.Node()) {
				continue
			}
			if call, ok := p.outer.Node().(*ast.CallExpr); ok && is[*ast.SelectorExpr](ast.Unparen(call.Fun)) {
				continue
			}
			scope := p.f.pkg.Types().Scope().Innermost(p.id.Pos())
			if scope == nil {
				continue
			}
			if s, o := scope.LookupParent(name, p.id.Pos()); o != nil && s != types.Universe {
				return nil, fmt.Errorf("`%s` means something else at %s", name, c.at(p.f, p.id.Pos()))
			}
		}
		if s := obj.Parent(); s != nil && s != f.pkg.Types().Scope() {
			if s.Lookup(name) != nil {
				return nil, fmt.Errorf("`%s` exists already there", name)
			}
			for other, o := range info.Uses {
				if other.Name == name && s.Contains(other.Pos()) && !s.Contains(o.Pos()) {
					return nil, fmt.Errorf("%s uses another `%s`", c.at(f, other.Pos()), name)
				}
			}
		}
	}
	for _, p := range places {
		p.f.replace(p.id.Pos(), p.id.End(), name)
		if t.plain[p.id] {
			continue
		}
		outer := p.outer
		for outer.ParentEdgeKind() == edge.ParenExpr_X {
			outer = outer.Parent()
		}
		if outer.ParentEdgeKind() == edge.UnaryExpr_X {
			if u := outer.Parent().Node().(*ast.UnaryExpr); u.Op == token.NOT {
				p.f.replace(u.OpPos, u.OpPos+1, "")
				continue
			}
		}
		p.f.replace(p.outer.Node().Pos(), p.outer.Node().Pos(), "!")
	}
	f.replace(id.Pos(), id.End(), name)
	if fn, ok := cur.Parent().Node().(*ast.FuncDecl); ok && fn.Doc != nil {
		if first := fn.Doc.List[0]; strings.HasPrefix(first.Text, "// "+id.Name+" ") {
			at := first.Pos() + 3
			f.replace(at, at+token.Pos(len(id.Name)), name)
		}
	}
	return c.changes()
}

// loseComments reports comments between two positions that no part covers.
func (c *changeSet) loseComments(f *changeFile, start, end token.Pos, kept [][2]token.Pos) error {
	for _, g := range f.pgf.File.Comments {
		if g.Pos() < start || g.End() > end {
			continue
		}
		if !slices.ContainsFunc(kept, func(k [2]token.Pos) bool { return k[0] <= g.Pos() && g.End() <= k[1] }) {
			return fmt.Errorf("the comment at %s would be lost; move it first", c.at(f, g.Pos()))
		}
	}
	return nil
}

// alternatives returns the conditions of which one has to hold.
func alternatives(e ast.Expr) []ast.Expr {
	if b, ok := ast.Unparen(e).(*ast.BinaryExpr); ok && b.Op == token.LOR {
		return append(alternatives(b.X), alternatives(b.Y)...)
	}
	return []ast.Expr{ast.Unparen(e)}
}

// ifChain returns an if with all that follow in its else, and the last else.
func ifChain(s *ast.IfStmt) (ifs []*ast.IfStmt, last *ast.BlockStmt) {
	for {
		ifs = append(ifs, s)
		switch e := s.Else.(type) {
		case *ast.IfStmt:
			s = e
			continue
		case *ast.BlockStmt:
			last = e
		}
		return ifs, last
	}
}

func (c *changeSet) ifToSwitch(f *changeFile, s *ast.IfStmt) ([]protocol.DocumentChange, error) {
	ifs, last := ifChain(s)
	info := f.pkg.TypesInfo()
	bodies := []*ast.BlockStmt{}
	subject := ""
	simple := true
	cases := make([][]string, len(ifs))
	for i, x := range ifs {
		if i > 0 && x.Init != nil {
			return nil, fmt.Errorf("the if at %s sets something first, which a case can't do", c.at(f, x.Pos()))
		}
		bodies = append(bodies, x.Body)
		for _, a := range alternatives(x.Cond) {
			b, ok := a.(*ast.BinaryExpr)
			if !ok || b.Op != token.EQL || hasEffects(info, b.X) || is[*ast.CompositeLit](ast.Unparen(b.X)) {
				simple = false
				break
			}
			x := f.source(b.X.Pos(), b.X.End())
			if subject == "" && info.Types[b.X].Value == nil {
				subject = x
			}
			if x != subject {
				simple = false
				break
			}
			cases[i] = append(cases[i], f.source(b.Y.Pos(), b.Y.End()))
		}
	}
	if last != nil {
		bodies = append(bodies, last)
	}
	var kept [][2]token.Pos
	for _, b := range bodies {
		if j := breaks(b.List); j != nil {
			return nil, fmt.Errorf("the break at %s would then leave only the switch", c.at(f, j.Pos()))
		}
		kept = append(kept, [2]token.Pos{b.Lbrace, b.Rbrace})
	}
	if err := c.loseComments(f, s.Pos(), s.End(), kept); err != nil {
		return nil, err
	}
	var out strings.Builder
	out.WriteString("switch ")
	if s.Init != nil {
		out.WriteString(f.source(s.Init.Pos(), s.Init.End()) + "; ")
	}
	if simple {
		out.WriteString(subject + " ")
	}
	out.WriteString("{")
	for i, b := range bodies {
		switch {
		case i == len(ifs):
			out.WriteString("\ndefault:")
		case simple:
			out.WriteString("\ncase " + strings.Join(cases[i], ", ") + ":")
		default:
			out.WriteString("\ncase " + f.source(ifs[i].Cond.Pos(), ifs[i].Cond.End()) + ":")
		}
		out.WriteString(strings.TrimRight(f.source(b.Lbrace+1, b.Rbrace), " \t\r\n"))
	}
	out.WriteString("\n}")
	f.replace(s.Pos(), s.End(), out.String())
	return c.changes()
}

// breaks finds a break that would belong to a switch around the statements.
func breaks(list []ast.Stmt) (found ast.Stmt) {
	for _, s := range list {
		ast.Inspect(s, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.FuncLit, *ast.ForStmt, *ast.RangeStmt, *ast.SwitchStmt, *ast.TypeSwitchStmt, *ast.SelectStmt:
				return false
			case *ast.BranchStmt:
				if n.Tok == token.BREAK && n.Label == nil {
					found = n
				}
			}
			return true
		})
	}
	return found
}

func (c *changeSet) switchToIf(f *changeFile, s *ast.SwitchStmt) ([]protocol.DocumentChange, error) {
	info := f.pkg.TypesInfo()
	if s.Tag != nil && hasEffects(info, s.Tag) {
		return nil, fmt.Errorf("`%s` would run once for each case; assign it to a variable first", f.source(s.Tag.Pos(), s.Tag.End()))
	}
	part := func(e ast.Expr, and bool) string {
		text := f.source(e.Pos(), e.End())
		switch e.(type) {
		case *ast.Ident, *ast.BasicLit, *ast.SelectorExpr, *ast.CallExpr, *ast.ParenExpr, *ast.UnaryExpr, *ast.IndexExpr, *ast.StarExpr:
			return text
		}
		if and || strings.Contains(text, "{") {
			return "(" + text + ")"
		}
		return text
	}
	var kept [][2]token.Pos
	var parts []string
	end := ""
	for i, cl := range s.Body.List {
		cl := cl.(*ast.CaseClause)
		stop := s.Body.Rbrace
		if i+1 < len(s.Body.List) {
			stop = s.Body.List[i+1].Pos()
		}
		if b := breaks(cl.Body); b != nil {
			return nil, fmt.Errorf("the break at %s leaves the switch, which an if can't do", c.at(f, b.Pos()))
		}
		if n := len(cl.Body); n > 0 {
			if b, ok := cl.Body[n-1].(*ast.BranchStmt); ok && b.Tok == token.FALLTHROUGH {
				return nil, fmt.Errorf("the case at %s falls through to the next", c.at(f, cl.Pos()))
			}
		}
		kept = append(kept, [2]token.Pos{cl.Colon, stop})
		body := " {" + strings.TrimRight(f.source(cl.Colon+1, stop), " \t\r\n") + "\n}"
		if cl.List == nil {
			end = body
			continue
		}
		var conds []string
		for _, e := range cl.List {
			if s.Tag == nil {
				conds = append(conds, part(e, false))
			} else {
				conds = append(conds, part(s.Tag, true)+" == "+part(e, true))
			}
		}
		parts = append(parts, strings.Join(conds, " || ")+body)
	}
	if len(parts) == 0 {
		return nil, fmt.Errorf("this switch has no case to ask for")
	}
	if err := c.loseComments(f, s.Pos(), s.End(), kept); err != nil {
		return nil, err
	}
	if s.Init != nil {
		parts[0] = f.source(s.Init.Pos(), s.Init.End()) + "; " + parts[0]
	}
	text := "if " + strings.Join(parts, " else if ")
	if end != "" {
		text += " else" + end
	}
	f.replace(s.Pos(), s.End(), text)
	return c.changes()
}

// nested returns the if that is all there is in an if, where neither has an else.
func nested(s *ast.IfStmt) *ast.IfStmt {
	if s.Else != nil || len(s.Body.List) != 1 {
		return nil
	}
	in, ok := s.Body.List[0].(*ast.IfStmt)
	if !ok || in.Else != nil || in.Init != nil {
		return nil
	}
	return in
}

func (c *changeSet) mergeIf(f *changeFile, s *ast.IfStmt) ([]protocol.DocumentChange, error) {
	in := nested(s)
	if in == nil {
		return nil, fmt.Errorf("there are no two ifs here that could be one")
	}
	if err := c.loseComments(f, s.Pos(), s.End(), [][2]token.Pos{{in.Body.Lbrace, in.Body.Rbrace}}); err != nil {
		return nil, err
	}
	side := func(e ast.Expr) string {
		text := f.source(e.Pos(), e.End())
		if b, ok := e.(*ast.BinaryExpr); ok && b.Op == token.LOR {
			return "(" + text + ")"
		}
		return text
	}
	f.replace(s.Cond.Pos(), s.End(), side(s.Cond)+" && "+side(in.Cond)+" "+f.source(in.Body.Pos(), in.Body.End()))
	return c.changes()
}

func splittable(s *ast.IfStmt) *ast.BinaryExpr {
	b, ok := ast.Unparen(s.Cond).(*ast.BinaryExpr)
	if !ok || b.Op != token.LAND || s.Else != nil {
		return nil
	}
	return b
}

func (c *changeSet) splitIf(f *changeFile, s *ast.IfStmt) ([]protocol.DocumentChange, error) {
	b := splittable(s)
	if b == nil {
		return nil, fmt.Errorf("this condition has no && at the top, or there is an else")
	}
	if err := c.loseComments(f, s.Pos(), s.Body.Lbrace, nil); err != nil {
		return nil, err
	}
	src := func(e ast.Expr) string { e = ast.Unparen(e); return f.source(e.Pos(), e.End()) }
	f.replace(s.Cond.Pos(), s.Body.Lbrace, src(b.X)+" {\nif "+src(b.Y)+" ")
	f.replace(s.End(), s.End(), "\n}")
	return c.changes()
}

// conditionRefactorings lists what can be done with the if or switch at a place.
func conditionRefactorings(s ast.Node, add func(op, param, title string)) {
	switch s := s.(type) {
	case *ast.IfStmt:
		if s.Else != nil {
			add(opToSwitch, "", "Turn if and else into a switch")
		}
		if nested(s) != nil {
			add(opMergeIf, "", "Make one if of this and the one inside")
		}
		if splittable(s) != nil {
			add(opSplitIf, "", "Make two ifs of this one, at its last &&")
		}
	case *ast.SwitchStmt:
		if len(s.Body.List) > 0 {
			add(opToIf, "", "Turn this switch into if and else")
		}
	}
}
