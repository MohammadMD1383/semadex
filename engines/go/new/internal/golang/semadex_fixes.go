// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"cmp"
	"context"
	"fmt"
	"go/ast"
	"go/token"
	"go/types"
	"slices"
	"strings"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/util/typesutil"
	"golang.org/x/tools/internal/typesinternal"
)

// semadexFixes adds quick fixes for type errors that gopls has none for.
func semadexFixes(ctx context.Context, req *codeActionsRequest, terr types.Error, start, end token.Pos) {
	// The edits are made in a file of their own, so each fix starts afresh.
	fix := func(title string, edit func(c *changeSet, f *changeFile, cur inspector.Cursor) bool) {
		c := newChangeSet(ctx, req.snapshot)
		f := &changeFile{pkg: req.pkg, pgf: req.pgf, imports: make(map[string]string)}
		c.files[req.pgf.URI] = f
		cur, ok := req.pgf.Cursor().FindByPos(start, end)
		if !ok || len(req.pkg.ParseErrors()) > 0 || !edit(c, f, cur) {
			return
		}
		if changes, err := c.changes(); err == nil && len(changes) > 0 {
			req.addEditAction(title, nil, changes...)
		}
	}
	info := req.pkg.TypesInfo()
	title := ""
	if strings.HasPrefix(terr.Msg, "undefined: ") || strings.Contains(terr.Msg, " undefined (type ") {
		fixName(req, start, end, fix)
	}
	switch {
	case strings.Contains(terr.Msg, "has no field or method"):
		fixField(req, start, end, fix)

	case strings.HasPrefix(terr.Msg, "invalid operation: cannot indirect "):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.StarExpr)(nil)) {
			s := c.Node().(*ast.StarExpr)
			fix("Remove the *", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
				f.replace(s.Star, s.X.Pos(), "")
				return true
			})
			break
		}

	case strings.HasSuffix(terr.Msg, "permits only one iteration variable"), strings.HasSuffix(terr.Msg, "permits no iteration variables"):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.RangeStmt)(nil)) {
			s := c.Node().(*ast.RangeStmt)
			from, to := s.Key.Pos(), s.Range
			if strings.HasSuffix(terr.Msg, "variable") {
				if s.Value == nil {
					break
				}
				from, to = s.Key.End(), s.Value.End()
			}
			fix("Remove "+cond(from == s.Key.Pos(), "the variables", "the second variable"), func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
				f.replace(from, to, "")
				return true
			})
			break
		}

	case strings.Contains(terr.Msg, "(mismatched types "):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.BinaryExpr)(nil)) {
			b := c.Node().(*ast.BinaryExpr)
			x, y := info.TypeOf(b.X), info.TypeOf(b.Y)
			if x == nil || y == nil {
				break
			}
			for _, o := range []struct {
				e    ast.Expr
				have types.Type
				want types.Type
			}{{b.Y, y, x}, {b.X, x, y}} {
				if !convertible(o.have, o.want) || !types.Comparable(o.want) {
					continue
				}
				name := types.TypeString(o.want, typesinternal.FileQualifier(req.pgf.File, req.pkg.Types()))
				fix(fmt.Sprintf("Convert %s to %s", req.pgf.Src[req.pgf.Tok.Offset(o.e.Pos()):req.pgf.Tok.Offset(o.e.End())], name), func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
					f.replace(o.e.Pos(), o.e.End(), f.conversion(o.want, o.e))
					return true
				})
			}
			break
		}

	case strings.HasPrefix(terr.Msg, "assignment mismatch: "):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.AssignStmt)(nil)) {
			s := c.Node().(*ast.AssignStmt)
			if len(s.Rhs) != 1 || !inList(c) {
				break
			}
			results, ok := info.TypeOf(s.Rhs[0]).(*types.Tuple)
			if !ok || results.Len() <= len(s.Lhs) {
				break
			}
			missing := results.Len() - len(s.Lhs)
			if missing == 1 && types.Identical(results.At(results.Len()-1).Type(), types.Universe.Lookup("error").Type()) {
				_, known := info.Scopes[req.pgf.File].Innermost(s.Pos()).LookupParent("err", s.Pos())
				if s.Tok == token.DEFINE || known != nil && is[*types.Var](known) {
					fix("Take the error too and handle it", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
						f.replace(s.Lhs[len(s.Lhs)-1].End(), s.Lhs[len(s.Lhs)-1].End(), ", err")
						then := f.onError(c, f.qualifier(s.Pos()))
						f.replace(s.End(), s.End(), "\nif err != nil {\n"+then+"\n}")
						return true
					})
				}
			}
			fix("Ignore the other results", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
				f.replace(s.Lhs[len(s.Lhs)-1].End(), s.Lhs[len(s.Lhs)-1].End(), strings.Repeat(", _", missing))
				return true
			})
			break
		}

	case strings.HasPrefix(terr.Msg, "declared and not used: "):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		switch cur.ParentEdgeKind() {
		case edge.RangeStmt_Key, edge.RangeStmt_Value:
			s := cur.Parent().Node().(*ast.RangeStmt)
			name := cur.Node().(*ast.Ident)
			fix("Remove variable "+name.Name, func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
				blank := func(e ast.Expr) bool { id, ok := e.(*ast.Ident); return e == nil || ok && id.Name == "_" }
				switch {
				case name == s.Key && s.Value != nil && !blank(s.Value):
					f.replace(name.Pos(), name.End(), "_")
				case name == s.Value && !blank(s.Key):
					f.replace(s.Key.End(), name.End(), "")
				default:
					f.replace(s.Key.Pos(), s.Range, "")
				}
				return true
			})
		}

	case strings.HasPrefix(terr.Msg, "no new variables on left side"):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.AssignStmt)(nil)) {
			if s := c.Node().(*ast.AssignStmt); s.Tok == token.DEFINE {
				fix("Assign with =", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
					f.replace(s.TokPos, s.TokPos+2, "=")
					return true
				})
			}
			break
		}

	case strings.HasPrefix(terr.Msg, "too many return values"):
		cur, _ := req.pgf.Cursor().FindByPos(start, end)
		for c := range cur.Enclosing((*ast.ReturnStmt)(nil)) {
			fixReturn(info, c, fix)
			fixResults(info, c, fix)
			break
		}

	case strings.HasPrefix(terr.Msg, "missing return"):
		fix("Return zero values at the end", func(_ *changeSet, f *changeFile, cur inspector.Cursor) bool {
			for c := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
				var sig *types.Signature
				var body *ast.BlockStmt
				switch n := c.Node().(type) {
				case *ast.FuncDecl:
					body = n.Body
					if o, ok := info.Defs[n.Name].(*types.Func); ok {
						sig = o.Signature()
					}
				case *ast.FuncLit:
					body = n.Body
					sig, _ = info.TypeOf(n).(*types.Signature)
				}
				if sig == nil || body == nil {
					return false
				}
				text := "return"
				if first := sig.Results().At(0); first.Name() == "" || first.Name() == "_" {
					var values []string
					for v := range sig.Results().Variables() {
						zero, ok := typesinternal.ZeroString(v.Type(), f.qualifier(body.Rbrace))
						if !ok {
							return false
						}
						values = append(values, zero)
					}
					text += " " + strings.Join(values, ", ")
				}
				f.replace(body.Rbrace, body.Rbrace, "\n"+text+"\n")
				return true
			}
			return false
		})

	case strings.HasPrefix(terr.Msg, "cannot use "):
		cur, ok := req.pgf.Cursor().FindByPos(start, end)
		if !ok {
			return
		}
		e, ok := cur.Node().(ast.Expr)
		if !ok {
			return
		}
		have, want := info.TypeOf(e), typesutil.FromContext(info, cur)
		if have == nil || want == nil || want == types.Typ[types.Invalid] || have == types.Typ[types.Invalid] || types.AssignableTo(have, want) {
			return
		}
		text, drop := "", false
		source := func(f *changeFile) string { return f.source(e.Pos(), e.End()) }
		p, isPtr := have.Underlying().(*types.Pointer)
		w, wantsPtr := want.Underlying().(*types.Pointer)
		_, isLit := ast.Unparen(e).(*ast.CompositeLit)
		star, isStar := e.(*ast.StarExpr)
		and, isAnd := e.(*ast.UnaryExpr)
		switch {
		case isStar && types.AssignableTo(info.TypeOf(star.X), want):
			title = "Remove the *"
			source = func(f *changeFile) string { return f.source(star.X.Pos(), star.X.End()) }
			drop = true
		case isAnd && and.Op == token.AND && types.AssignableTo(info.TypeOf(and.X), want):
			title = "Remove the &"
			source = func(f *changeFile) string { return f.source(and.X.Pos(), and.X.End()) }
			drop = true
		case types.IsInterface(want) && types.AssignableTo(types.NewPointer(have), want) && (isLit || info.Types[e].Addressable()):
			title, text = "Use its address", "&" // its methods are those of the pointer
		case isPtr && types.AssignableTo(p.Elem(), want):
			title, text = "Use what it points to", "*"
		case wantsPtr && types.AssignableTo(have, w.Elem()) && (isLit || info.Types[e].Addressable()):
			title, text = "Use its address", "&"
		case convertible(have, want):
			title = "Convert to " + types.TypeString(want, typesinternal.FileQualifier(req.pgf.File, req.pkg.Types()))
		default:
			return
		}
		fix(title, func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
			if text != "" || drop {
				if is[*ast.BinaryExpr](e) {
					return false
				}
				f.replace(e.Pos(), e.End(), text+source(f))
				return true
			}
			f.replace(e.Pos(), e.End(), f.conversion(want, e))
			return true
		})
	}
}

// typeSpec calls edit with the declaration of a type of this package.
func (ch *changeSet) typeSpec(req *codeActionsRequest, f *changeFile, named *types.Named, edit func(*changeFile, inspector.Cursor) bool) bool {
	for _, pgf := range req.pkg.CompiledGoFiles() {
		if pgf.File.FileStart > named.Obj().Pos() || named.Obj().Pos() >= pgf.File.FileEnd {
			continue
		}
		g := f
		if pgf.URI != f.pgf.URI {
			g = &changeFile{pkg: req.pkg, pgf: pgf, imports: make(map[string]string)}
			ch.files[pgf.URI] = g
		}
		for d := range pgf.Cursor().Preorder((*ast.TypeSpec)(nil)) {
			if req.pkg.TypesInfo().Defs[d.Node().(*ast.TypeSpec).Name] == named.Obj() {
				return edit(g, d)
			}
		}
	}
	return false
}

// fixReturn offers to leave out the values that a return statement has too many of.
func fixReturn(info *types.Info, ret inspector.Cursor, fix func(string, func(*changeSet, *changeFile, inspector.Cursor) bool)) {
	sig := typesutil.EnclosingSignature(ret, info)
	values := ret.Node().(*ast.ReturnStmt).Results
	if sig == nil || sig.Results().Len() == 0 || len(values) <= sig.Results().Len() {
		return
	}
	var keep []ast.Expr
	for _, e := range values {
		if t := info.TypeOf(e); len(keep) < sig.Results().Len() && t != nil && types.AssignableTo(t, sig.Results().At(len(keep)).Type()) {
			keep = append(keep, e)
		}
	}
	if len(keep) < sig.Results().Len() {
		return
	}
	fix("Leave out the values that are too many", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
		var list []string
		for _, e := range keep {
			list = append(list, f.source(e.Pos(), e.End()))
		}
		f.replace(values[0].Pos(), values[len(values)-1].End(), strings.Join(list, ", "))
		return true
	})
}

// fixResults offers to let a function return what one of its return statements does.
func fixResults(info *types.Info, ret inspector.Cursor, fix func(string, func(*changeSet, *changeFile, inspector.Cursor) bool)) {
	for c := range ret.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		var ftype *ast.FuncType
		switch n := c.Node().(type) {
		case *ast.FuncDecl:
			ftype = n.Type
		case *ast.FuncLit:
			ftype = n.Type
		}
		if ftype.Results != nil && len(ftype.Results.List) > 0 && len(ftype.Results.List[0].Names) > 0 {
			return
		}
		if ftype.Results != nil { // other return statements would have too few
			n := 0
			for d := range c.Preorder((*ast.ReturnStmt)(nil), (*ast.FuncLit)(nil)) {
				if is[*ast.ReturnStmt](d.Node()) {
					n++
				}
			}
			if n > 1 {
				return
			}
		}
		var results []types.Type
		old := 0
		if ftype.Results != nil {
			old = len(ftype.Results.List)
		}
		for i, e := range ret.Node().(*ast.ReturnStmt).Results {
			t := info.TypeOf(e)
			if tuple, ok := t.(*types.Tuple); ok {
				for v := range tuple.Variables() {
					results = append(results, v.Type())
				}
				continue
			}
			if i < old {
				t = info.TypeOf(ftype.Results.List[i].Type)
			}
			if t == nil || t == types.Typ[types.Invalid] {
				return
			}
			if t = types.Default(t); t == types.Typ[types.UntypedNil] {
				t = types.Universe.Lookup("error").Type()
			}
			results = append(results, t)
		}
		fix("Change what the function returns to this", func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
			var list []string
			for _, t := range results {
				list = append(list, types.TypeString(t, f.qualifier(ftype.Pos())))
			}
			text := strings.Join(list, ", ")
			if len(list) > 1 {
				text = "(" + text + ")"
			}
			if ftype.Results != nil {
				f.replace(ftype.Results.Pos(), ftype.Results.End(), text)
			} else {
				f.replace(ftype.Params.End(), ftype.Params.End(), " "+text)
			}
			return true
		})
		return
	}
}

// conversion returns the source of an expression converted to a type.
func (f *changeFile) conversion(want types.Type, e ast.Expr) string {
	t := types.TypeString(want, f.qualifier(e.Pos()))
	if strings.ContainsAny(t[:1], "*<(") || strings.HasPrefix(t, "func") || strings.HasPrefix(t, "chan") {
		t = "(" + t + ")"
	}
	return t + "(" + f.source(ast.Unparen(e).Pos(), ast.Unparen(e).End()) + ")"
}

// semadexOwn reports whether a package belongs to the project, so that its code can change.
func semadexOwn(snapshot *cache.Snapshot, pkg *types.Package) bool {
	for _, path := range snapshot.WorkspacePackages().All() {
		if string(path) == pkg.Path() {
			return true
		}
	}
	return false
}

// fixName offers the names that are nearly the unknown one.
func fixName(req *codeActionsRequest, start, end token.Pos, fix func(string, func(*changeSet, *changeFile, inspector.Cursor) bool)) {
	info := req.pkg.TypesInfo()
	cur, ok := req.pgf.Cursor().FindByPos(start, end)
	if !ok {
		return
	}
	var name *ast.Ident
	var known []string
	switch n := cur.Node().(type) {
	case *ast.SelectorExpr:
		name = n.Sel
	case *ast.Ident:
		name = n
	default:
		return
	}
	call, inside := false, false
	add := func(o types.Object) {
		if !o.Exported() && o.Pkg() != nil && o.Pkg() != req.pkg.Types() {
			return
		}
		if _, isFunc := o.Type().Underlying().(*types.Signature); call && !isFunc && !is[*types.TypeName](o) && !is[*types.Builtin](o) {
			return
		}
		if inside && is[*types.TypeName](o) { // rather a package that is not imported
			return
		}
		known = append(known, o.Name())
	}
	sel, _ := cur.Node().(*ast.SelectorExpr)
	if sel == nil {
		sel, _ = cur.Parent().Node().(*ast.SelectorExpr)
		if sel != nil && sel.Sel == name {
			cur = cur.Parent()
		} else {
			sel = nil
		}
	}
	call = cur.ParentEdgeKind() == edge.CallExpr_Fun
	inside = cur.ParentEdgeKind() == edge.SelectorExpr_X
	if sel != nil {
		if id, ok := sel.X.(*ast.Ident); ok {
			if p, ok := info.Uses[id].(*types.PkgName); ok {
				for _, n := range p.Imported().Scope().Names() {
					add(p.Imported().Scope().Lookup(n))
				}
			}
		}
		if t := info.TypeOf(sel.X); t != nil && len(known) == 0 && t != types.Typ[types.Invalid] {
			if !types.IsInterface(t) && !is[*types.Pointer](types.Unalias(t)) {
				t = types.NewPointer(t)
			}
			for m := range types.NewMethodSet(t).Methods() {
				add(m.Obj())
			}
			if s, ok := typesinternal.Unpointer(t).Underlying().(*types.Struct); ok {
				for f := range s.Fields() {
					add(f)
				}
			}
		}
	} else {
		if cur.ParentEdgeKind() == edge.KeyValueExpr_Key {
			return
		}
		here := info.Scopes[req.pgf.File].Innermost(name.Pos())
		for s := here; s != nil; s = s.Parent() {
			for _, n := range s.Names() {
				if in, o := here.LookupParent(n, name.Pos()); in == s {
					add(o)
				}
			}
		}
	}
	type near struct {
		name string
		far  int
	}
	var best []near
	for _, k := range known {
		if d := distance(strings.ToLower(k), strings.ToLower(name.Name)); k != name.Name && k != "_" && (d == 0 || d <= min(len(k), len(name.Name))/3) {
			best = append(best, near{k, d})
		}
	}
	slices.SortStableFunc(best, func(a, b near) int {
		return cmp.Or(a.far-b.far, distance(a.name, name.Name)-distance(b.name, name.Name))
	})
	best = slices.CompactFunc(best, func(a, b near) bool { return a.name == b.name })
	for i, b := range best {
		if i == 2 {
			break
		}
		fix("Change "+name.Name+" to "+b.name, func(_ *changeSet, f *changeFile, _ inspector.Cursor) bool {
			f.replace(name.Pos(), name.End(), b.name)
			return true
		})
	}
}

// distance counts the letters to add, drop, replace or swap with their neighbor to get from a to b.
func distance(a, b string) int {
	if n := len(a) - len(b); max(n, -n) > 4 {
		return 99
	}
	var old, last []int
	now := make([]int, len(b)+1)
	for j := range now {
		now[j] = j
	}
	for i := range len(a) {
		old, last, now = last, now, make([]int, len(b)+1)
		now[0] = i + 1
		for j := range len(b) {
			now[j+1] = min(last[j+1]+1, now[j]+1, last[j]+1)
			if a[i] == b[j] {
				now[j+1] = min(now[j+1], last[j])
			}
			if i > 0 && j > 0 && a[i] == b[j-1] && a[i-1] == b[j] {
				now[j+1] = min(now[j+1], old[j-1]+1)
			}
		}
	}
	return now[len(b)]
}

// convertible reports whether a conversion does what one expects: between numbers, and between text and
// bytes, and between types that are the same underneath. A number as a string would be a character.
func convertible(have, want types.Type) bool {
	if !types.ConvertibleTo(have, want) {
		return false
	}
	kind := func(t types.Type) types.BasicInfo {
		if b, ok := t.Underlying().(*types.Basic); ok {
			return b.Info()
		}
		return 0
	}
	h, w := kind(have), kind(want)
	letter := types.Default(have).Underlying() == types.Universe.Lookup("rune").Type().Underlying() || types.Default(have).Underlying() == types.Universe.Lookup("byte").Type().Underlying()
	return !(h&types.IsInteger != 0 && w&types.IsString != 0 && !letter) && !types.IsInterface(want)
}

// fixField offers to add the field that a selector names to its struct.
func fixField(req *codeActionsRequest, start, end token.Pos, fix func(string, func(*changeSet, *changeFile, inspector.Cursor) bool)) {
	info := req.pkg.TypesInfo()
	cur, ok := req.pgf.Cursor().FindByPos(start, end)
	if !ok {
		return
	}
	for c := range cur.Enclosing((*ast.SelectorExpr)(nil)) {
		sel := c.Node().(*ast.SelectorExpr)
		if sel.Sel.Pos() != start && sel.Pos() != start || c.ParentEdgeKind() == edge.CallExpr_Fun {
			return
		}
		t := info.TypeOf(sel.X)
		if t == nil {
			return
		}
		if p, ok := t.Underlying().(*types.Pointer); ok {
			t = p.Elem()
		}
		var in ast.Node // the struct, if it has no name
		owner := ""
		named, ok := types.Unalias(t).(*types.Named)
		if ok {
			if !is[*types.Struct](named.Underlying()) || named.Obj().Pkg() != req.pkg.Types() {
				return
			}
			owner = named.Obj().Name() + "."
		} else if s, ok := types.Unalias(t).(*types.Struct); ok && s.NumFields() > 0 {
			at := s.Field(0).Pos()
			if field, ok := req.pgf.Cursor().FindByPos(at, at); ok {
				for c := range field.Enclosing((*ast.StructType)(nil)) {
					in = c.Node()
					break
				}
			}
			if in == nil {
				return
			}
		} else {
			return
		}
		var typ types.Type
		if s, ok := c.Parent().Node().(*ast.AssignStmt); ok && c.ParentEdgeKind() == edge.AssignStmt_Lhs {
			if i := slices.Index(s.Lhs, ast.Expr(sel)); i >= 0 && len(s.Lhs) == len(s.Rhs) {
				typ = info.TypeOf(s.Rhs[i])
			} else if tuple, ok := info.TypeOf(s.Rhs[0]).(*types.Tuple); ok && i >= 0 && i < tuple.Len() {
				typ = tuple.At(i).Type()
			}
		} else {
			typ = typesutil.FromContext(info, c)
		}
		if typ == nil || typ == types.Typ[types.Invalid] || typ == types.Typ[types.UntypedNil] {
			typ = types.Universe.Lookup("any").Type()
		}
		typ = types.Default(typ)
		write := func(g *changeFile, s *ast.StructType) {
			g.replace(s.Fields.Closing, s.Fields.Closing, "\n"+sel.Sel.Name+" "+types.TypeString(typ, g.qualifier(s.Pos()))+"\n")
		}
		fix("Declare field "+owner+sel.Sel.Name, func(ch *changeSet, f *changeFile, _ inspector.Cursor) bool {
			if in != nil {
				write(f, in.(*ast.StructType))
				return true
			}
			return ch.typeSpec(req, f, named, func(g *changeFile, spec inspector.Cursor) bool {
				s, ok := spec.Node().(*ast.TypeSpec).Type.(*ast.StructType)
				if ok {
					write(g, s)
				}
				return ok
			})
		})
		return
	}
}
