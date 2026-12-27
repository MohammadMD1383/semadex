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
	"unicode/utf8"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/protocol"
)

// Refactorings that change what a declaration is, and with it how it is used: a function and a method,
// a list of parameters and a struct, a value inside and a parameter, a field and its methods.

// firstOwn returns the type that a function could be a method of: that of its first parameter.
func firstOwn(f *changeFile, d *funcDecl) (*types.Named, bool) {
	sig := d.obj.Signature()
	if d.body == nil || sig.Recv() != nil || sig.TypeParams().Len() > 0 || sig.Params().Len() == 0 || sig.Variadic() && sig.Params().Len() == 1 {
		return nil, false
	}
	if d.name.Name == "main" || d.name.Name == "init" || isTest(f.pgf.URI) && isTestFunction(d.name.Name) {
		return nil, false
	}
	return ownType(f, sig.Params().At(0).Type())
}

func isTestFunction(name string) bool {
	return slices.ContainsFunc([]string{"Test", "Benchmark", "Fuzz", "Example"}, func(p string) bool { return strings.HasPrefix(name, p) })
}

// ownType returns the type of this package that t is or points to, if it can have methods.
func ownType(f *changeFile, t types.Type) (*types.Named, bool) {
	if p, ok := types.Unalias(t).(*types.Pointer); ok {
		t = p.Elem()
	}
	n, ok := types.Unalias(t).(*types.Named)
	if !ok || n.Obj().Pkg() != f.pkg.Types() || n.Obj().Parent() != f.pkg.Types().Scope() || n.TypeParams().Len() > 0 {
		return nil, false
	}
	return n, !types.IsInterface(n) && !is[*types.Pointer](n.Underlying())
}

// fullType tells types apart that were checked with different packages, where [types.Identical] says no.
func fullType(t types.Type) string { return types.TypeString(types.Unalias(t), (*types.Package).Path) }

func isPointer(t types.Type) bool { return is[*types.Pointer](types.Unalias(t)) }

// A place where a function is used.
type functionUse struct {
	f     *changeFile
	id    *ast.Ident
	fun   inspector.Cursor // with its qualifier or receiver, without parentheses
	outer inspector.Cursor // with parentheses
	call  *ast.CallExpr    // nil if it is used as a value
}

// functionUses finds the uses of a function that is alone: no interface asks for it.
func (c *changeSet) functionUses(d *funcDecl) ([]functionUse, error) {
	if d.isBodyless() {
		return nil, fmt.Errorf("the body of `%s` is outside Go, in assembly or behind a directive", d.name.Name)
	}
	ds, err := c.family(d)
	if err != nil {
		return nil, err
	}
	for _, o := range ds {
		if o.obj != d.obj {
			return nil, fmt.Errorf("`%s` has to stay as it is for %s", d.name.Name, c.at(o.f, o.name.Pos()))
		}
	}
	loc, err := d.location()
	if err != nil {
		return nil, err
	}
	if d.obj.Signature().Recv() != nil {
		fh, err := c.snapshot.ReadFile(c.ctx, loc.URI)
		if err != nil {
			return nil, err
		}
		if impl, err := Implementation(c.ctx, c.snapshot, fh, loc.Range); err != nil {
			return nil, err
		} else if len(impl) > 0 {
			return nil, fmt.Errorf("`%s` implements an interface method, at %s:%d", d.name.Name, c.show(impl[0].URI), impl[0].Range.Start.Line+1)
		}
	}
	if err := c.inTemplate(fmt.Sprintf("a template calls `%s`,", d.name.Name), loc); err != nil {
		return nil, err
	}
	refs, err := c.uses(ds)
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
	var out []functionUse
	for _, r := range refs {
		f, err := c.file(r.URI)
		if err != nil {
			return nil, err
		}
		cur, id, ok := f.identAt(r.Range)
		if !ok {
			return nil, fmt.Errorf("%s:%d uses `%s` in a way that can't be changed", c.show(r.URI), r.Range.Start.Line+1, d.name.Name)
		}
		if f.pkg.TypesInfo().Uses[id] == nil {
			continue
		}
		u := functionUse{f: f, id: id, fun: cur}
		if cur.ParentEdgeKind() == edge.SelectorExpr_Sel {
			u.fun = cur.Parent()
		}
		u.outer = u.fun
		for u.outer.ParentEdgeKind() == edge.ParenExpr_X {
			u.outer = u.outer.Parent()
		}
		if u.outer.ParentEdgeKind() == edge.CallExpr_Fun {
			u.call = u.outer.Parent().Node().(*ast.CallExpr)
			if n := len(u.call.Args); n == 1 && is[*types.Tuple](f.pkg.TypesInfo().TypeOf(u.call.Args[0])) && d.obj.Signature().Params().Len() != 0 {
				return nil, fmt.Errorf("%s passes the results of another call directly; assign them to variables first", c.at(f, u.call.Pos()))
			}
		}
		out = append(out, u)
	}
	return out, nil
}

// operand returns the source of an expression as something that a selector can follow.
func operand(f *changeFile, e ast.Expr) string {
	text := f.text(e.Pos(), e.End())
	switch ast.Unparen(e).(type) {
	case *ast.Ident, *ast.SelectorExpr, *ast.CallExpr, *ast.IndexExpr, *ast.IndexListExpr, *ast.TypeAssertExpr:
		return text
	}
	if is[*ast.ParenExpr](e) {
		return text
	}
	return "(" + text + ")"
}

func joinSlots(list []slot) string {
	var out []string
	for i, w := range list {
		switch {
		case w.name == "":
			out = append(out, w.text)
		case i+1 < len(list) && list[i+1].text == w.text && list[i+1].name != "":
			out = append(out, w.name)
		default:
			out = append(out, w.name+" "+w.text)
		}
	}
	return "(" + strings.Join(out, ", ") + ")"
}

// toMethod makes a function a method of the type of its first parameter.
func (c *changeSet) toMethod(f *changeFile, d *funcDecl) ([]protocol.DocumentChange, error) {
	named, ok := firstOwn(f, d)
	if !ok {
		return nil, fmt.Errorf("the first parameter of `%s` is not of a type of this package that can have methods", d.name.Name)
	}
	if o, _, _ := types.LookupFieldOrMethod(named, true, f.pkg.Types(), d.name.Name); o != nil {
		return nil, fmt.Errorf("`%s` has a `%s` already", named.Obj().Name(), d.name.Name)
	}
	uses, err := c.functionUses(d)
	if err != nil {
		return nil, err
	}
	first := d.obj.Signature().Params().At(0).Type()
	typeAt := func(g *changeFile, pos token.Pos) string {
		t := g.qualify(string(f.pkg.Metadata().PkgPath), string(f.pkg.Metadata().Name), named.Obj().Name(), pos) + named.Obj().Name()
		if isPointer(first) {
			return "(*" + t + ")"
		}
		return t
	}
	for _, u := range uses {
		g, call := u.f, u.call
		if call == nil {
			n := u.fun.Node()
			t := typeAt(g, n.Pos())
			g.replace(n.Pos(), n.End(), t+"."+d.name.Name)
			continue
		}
		if len(call.Args) == 0 {
			return nil, fmt.Errorf("%s does not fit the current signature; fix it first", c.at(g, call.Pos()))
		}
		x := call.Args[0]
		at := typeAt(g, call.Pos())
		g.rewrites = append(g.rewrites, rewrite{call.Pos(), call.End(), func() string {
			info := g.pkg.TypesInfo()
			var recv string
			inner := ast.Unparen(x)
			u, isUnary := inner.(*ast.UnaryExpr)
			star, isStar := inner.(*ast.StarExpr)
			switch {
			case isPointer(first) && isUnary && u.Op == token.AND && !is[*ast.CompositeLit](ast.Unparen(u.X)):
				recv = operand(g, u.X)
			case !isPointer(first) && isStar:
				recv = operand(g, star.X)
			case info.TypeOf(x) != nil && fullType(info.TypeOf(x)) == fullType(first) && info.Types[x].Value == nil:
				recv = operand(g, x)
			default: // nil, a constant
				recv = at + "(" + g.text(x.Pos(), x.End()) + ")"
			}
			var rest []string
			for _, a := range call.Args[1:] {
				t := g.text(a.Pos(), a.End())
				if call.Ellipsis.IsValid() && a == call.Args[len(call.Args)-1] {
					t += "..."
				}
				rest = append(rest, t)
			}
			list := strings.Join(rest, ", ")
			if len(rest) > 0 && g.line(call.Args[1].Pos()) > g.line(call.Lparen) {
				list = "\n" + strings.Join(rest, ",\n") + ",\n"
			}
			return recv + "." + d.name.Name + "(" + list + ")"
		}})
	}
	slots := oldSlots(f, d.typ.Params)
	f.replace(d.name.Pos(), d.name.Pos(), joinSlots(slots[:1])+" ")
	f.replace(d.typ.Params.Pos(), d.typ.Params.End(), joinSlots(slots[1:]))
	return c.changes()
}

// toFunction makes a method a function with the receiver as its first parameter.
func (c *changeSet) toFunction(f *changeFile, cur inspector.Cursor, d *funcDecl) ([]protocol.DocumentChange, error) {
	decl, ok := cur.Parent().Node().(*ast.FuncDecl)
	if !ok || decl.Recv == nil || len(decl.Recv.List) != 1 {
		return nil, fmt.Errorf("`%s` is not a method", d.name.Name)
	}
	if err := f.fresh(d.name.Name); err != nil {
		return nil, err
	}
	uses, err := c.functionUses(d)
	if err != nil {
		return nil, err
	}
	recv := d.obj.Signature().Recv().Type()
	for _, u := range uses {
		g := u.f
		sel, ok := u.fun.Node().(*ast.SelectorExpr)
		if !ok {
			return nil, fmt.Errorf("%s uses `%s` in a way that can't be changed", c.at(g, u.id.Pos()), d.name.Name)
		}
		s := g.pkg.TypesInfo().Selections[sel]
		if s == nil {
			return nil, fmt.Errorf("%s uses `%s` in a way that can't be changed", c.at(g, u.id.Pos()), d.name.Name)
		}
		name := g.qualify(string(f.pkg.Metadata().PkgPath), string(f.pkg.Metadata().Name), d.name.Name, sel.Pos()) + d.name.Name
		if s.Kind() == types.MethodExpr {
			if fullType(s.Recv()) != fullType(recv) {
				return nil, fmt.Errorf("%s uses `%s` for another type of receiver", c.at(g, sel.Pos()), d.name.Name)
			}
			g.replace(sel.Pos(), sel.End(), name)
			continue
		}
		if u.call == nil {
			return nil, fmt.Errorf("%s uses `%s` as a value that remembers its receiver; change that place first", c.at(g, sel.Pos()), d.name.Name)
		}
		// By way of embedded fields.
		path, t := "", s.Recv()
		index := s.Index()
		for _, i := range index[:len(index)-1] {
			if p, ok := t.Underlying().(*types.Pointer); ok {
				t = p.Elem()
			}
			st, ok := t.Underlying().(*types.Struct)
			if !ok {
				return nil, fmt.Errorf("%s uses `%s` in a way that can't be changed", c.at(g, sel.Pos()), d.name.Name)
			}
			path += "." + st.Field(i).Name()
			t = st.Field(i).Type()
		}
		mark := ""
		if isPointer(recv) && !isPointer(t) {
			mark = "&"
		} else if !isPointer(recv) && isPointer(t) {
			mark = "*"
		}
		call := u.call
		g.rewrites = append(g.rewrites, rewrite{call.Pos(), call.End(), func() string {
			x := g.text(sel.X.Pos(), sel.X.End())
			if path != "" || mark != "" {
				x = operand(g, sel.X)
			}
			args := []string{mark + x + path}
			for _, a := range call.Args {
				t := g.text(a.Pos(), a.End())
				if call.Ellipsis.IsValid() && a == call.Args[len(call.Args)-1] {
					t += "..."
				}
				args = append(args, t)
			}
			if len(call.Args) > 0 && g.line(call.Args[0].Pos()) > g.line(call.Lparen) {
				return name + "(\n" + strings.Join(args, ",\n") + ",\n)"
			}
			return name + "(" + strings.Join(args, ", ") + ")"
		}})
	}
	params := oldSlots(f, d.typ.Params)
	first := oldSlots(f, decl.Recv)[0]
	if len(params) > 0 && params[0].name == "" && first.name != "" {
		for i := range params {
			params[i].name = "_"
		}
	} else if len(params) > 0 && params[0].name != "" && first.name == "" {
		first.name = "_"
	}
	f.replace(decl.Recv.Pos(), d.name.Pos(), "")
	f.replace(d.typ.Params.Pos(), d.typ.Params.End(), joinSlots(append([]slot{first}, params...)))
	return c.changes()
}

func withFirst(name string, change func(rune) rune) string {
	r, n := utf8.DecodeRuneInString(name)
	return string(change(r)) + name[n:]
}

// lowered is the name of an unexported counterpart: Count -> count, ID -> id, URLPath -> urlPath.
func lowered(name string) string {
	runes := []rune(name)
	n := 0
	for n < len(runes) && unicode.IsUpper(runes[n]) {
		n++
	}
	if n > 1 && n < len(runes) {
		n--
	}
	return strings.ToLower(string(runes[:n])) + string(runes[n:])
}

// structured returns the parameters that a struct could take: those with a name, without the context and
// a last one that takes any number.
func structured(d *funcDecl, slots []slot) (names []string) {
	if d.body == nil || d.obj.Signature().TypeParams().Len() > 0 || d.obj.Signature().RecvTypeParams().Len() > 0 {
		return nil
	}
	for i, s := range slots {
		if s.blank() || strings.HasPrefix(s.text, "...") || i == 0 && s.text == "context.Context" {
			continue
		}
		names = append(names, s.name)
	}
	return names
}

func structName(d *funcDecl) string {
	name := d.name.Name
	if recv := d.obj.Signature().Recv(); recv != nil {
		if n := receiverType(d.obj); n != nil && !strings.HasPrefix(name, n.Obj().Name()) {
			if d.name.IsExported() && !n.Obj().Exported() {
				return n.Obj().Name() + name + "Options"
			}
			name = n.Obj().Name() + withFirst(name, unicode.ToUpper)
		}
	}
	return name + "Options"
}

// parameterStruct makes a struct of parameters, as in `TotalOptions: price, count`.
func (c *changeSet) parameterStruct(f *changeFile, cur inspector.Cursor, d *funcDecl, param string) ([]protocol.DocumentChange, error) {
	name, list, _ := strings.Cut(param, ":")
	name = strings.TrimSpace(name)
	if err := f.fresh(name); err != nil {
		return nil, err
	}
	slots := oldSlots(f, d.typ.Params)
	can := structured(d, slots)
	want := can
	if strings.TrimSpace(list) != "" {
		want = nil
		for w := range strings.SplitSeq(list, ",") {
			w = strings.TrimSpace(w)
			if !slices.Contains(can, w) {
				return nil, fmt.Errorf("`%s` has no parameter `%s` that a struct could take", d.name.Name, w)
			}
			want = append(want, w)
		}
	}
	if len(want) == 0 {
		return nil, fmt.Errorf("`%s` has no parameters that a struct could take", d.name.Name)
	}
	uses, err := c.functionUses(d)
	if err != nil {
		return nil, err
	}
	// The struct comes where the first of them was.
	in := make(map[int]string) // index of a parameter -> field
	at := -1
	taken := make(map[string]bool)
	var fields []string
	exported := token.IsExported(name)
	for i, s := range slots {
		if !slices.Contains(want, s.name) {
			continue
		}
		if at < 0 {
			at = i
		}
		field := s.name
		if exported {
			field = withFirst(field, unicode.ToUpper)
			if low := strings.ToLower(field); low == "id" || low == "url" {
				field = strings.ToUpper(field)
			}
		}
		if taken[field] {
			return nil, fmt.Errorf("two fields would be named `%s`", field)
		}
		taken[field] = true
		in[i] = field
		fields = append(fields, field+" "+s.text)
	}
	info := f.pkg.TypesInfo()
	arg := "opts"
	for free := false; !free; {
		free = true
		ast.Inspect(cur.Parent().Node(), func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok && id.Name == arg {
				free = false
			}
			return free
		})
		if !free {
			arg += "_"
			if arg == "opts_" {
				arg = "options"
			}
		}
	}
	objs := make(map[types.Object]string)
	for i, field := range in {
		objs[d.obj.Signature().Params().At(i)] = field
	}
	for id, o := range info.Uses {
		if field, ok := objs[o]; ok {
			f.replace(id.Pos(), id.End(), arg+"."+field)
		}
	}
	var params []slot
	for i, s := range slots {
		if i == at {
			params = append(params, slot{name: arg, text: name})
		}
		if in[i] == "" {
			params = append(params, s)
		}
	}
	variadic := d.obj.Signature().Variadic()
	for _, u := range uses {
		g, call := u.f, u.call
		if call == nil {
			return nil, fmt.Errorf("%s uses `%s` as a value, not in a call; change that place first", c.at(g, u.id.Pos()), d.name.Name)
		}
		args := call.Args
		if s, ok := u.fun.Node().(*ast.SelectorExpr); ok {
			if sel := g.pkg.TypesInfo().Selections[s]; sel != nil && sel.Kind() == types.MethodExpr {
				return nil, fmt.Errorf("%s calls `%s` by way of its type; change that place first", c.at(g, u.id.Pos()), d.name.Name)
			}
		}
		if len(args) != len(slots) && (!variadic || len(args) < len(slots)-1) {
			return nil, fmt.Errorf("%s does not fit the current signature; fix it first", c.at(g, call.Pos()))
		}
		// What moves to the front of others must not notice.
		passed := false
		for i, a := range args {
			if i > at && in[i] == "" {
				passed = passed || hasEffects(g.pkg.TypesInfo(), a)
			} else if in[i] != "" && passed && hasEffects(g.pkg.TypesInfo(), a) {
				return nil, fmt.Errorf("%s calls something in `%s`, which would run earlier than now; assign it to a variable first", c.at(g, a.Pos()), g.source(a.Pos(), a.End()))
			}
		}
		typ := g.qualify(string(f.pkg.Metadata().PkgPath), string(f.pkg.Metadata().Name), name, call.Pos()) + name
		g.rewrites = append(g.rewrites, rewrite{call.Lparen, call.Rparen + 1, func() string {
			var parts, out []string
			for i, a := range args {
				if in[i] != "" {
					parts = append(parts, in[i]+": "+g.text(a.Pos(), a.End()))
				}
			}
			lit := typ + "{" + strings.Join(parts, ", ") + "}"
			if len(parts) > 3 || g.line(args[at].Pos()) > g.line(call.Lparen) {
				lit = typ + "{\n" + strings.Join(parts, ",\n") + ",\n}"
			}
			for i, a := range args {
				if i == at {
					out = append(out, lit)
				}
				if in[i] == "" {
					t := g.text(a.Pos(), a.End())
					if call.Ellipsis.IsValid() && i == len(args)-1 {
						t += "..."
					}
					out = append(out, t)
				}
			}
			return "(" + strings.Join(out, ", ") + ")"
		}})
	}
	f.replace(d.typ.Params.Pos(), d.typ.Params.End(), joinSlots(params))
	start, _ := topDecl(cur)
	f.replace(start, start, fmt.Sprintf("// %s holds parameters of [%s].\ntype %s struct {\n%s\n}\n\n", name, methodTitle(d), name, strings.Join(fields, "\n")))
	return c.changes()
}

func methodTitle(d *funcDecl) string {
	if d.obj.Signature().Recv() != nil {
		n := receiverType(d.obj)
		return n.Obj().Name() + "." + d.name.Name
	}
	return d.name.Name
}

// value returns the expression at a range in the body of a function, for a parameter to replace.
func (f *changeFile) value(start, end token.Pos) (*funcDecl, ast.Expr, bool) {
	for start < end && strings.ContainsAny(f.source(start, start+1), " \t\r\n") {
		start++
	}
	for start < end && strings.ContainsAny(f.source(end-1, end), " \t\r\n") {
		end--
	}
	if start == end {
		return nil, nil, false
	}
	cur, ok := f.pgf.Cursor().FindByPos(start, end)
	if !ok || cur.Node().Pos() != start || cur.Node().End() != end {
		return nil, nil, false
	}
	e, ok := cur.Node().(ast.Expr)
	if !ok {
		return nil, nil, false
	}
	info := f.pkg.TypesInfo()
	tv := info.Types[e]
	if !tv.IsValue() || tv.Type == nil || is[*types.Tuple](tv.Type) || tv.Type == types.Typ[types.UntypedNil] {
		return nil, nil, false
	}
	if id, ok := e.(*ast.Ident); ok && !is[*types.Const](info.Uses[id]) {
		return nil, nil, false
	}
	switch cur.ParentEdgeKind() {
	case edge.AssignStmt_Lhs, edge.IncDecStmt_X, edge.ExprStmt_X, edge.KeyValueExpr_Key, edge.ArrayType_Len, edge.CallExpr_Fun, edge.SelectorExpr_Sel, edge.GoStmt_Call, edge.DeferStmt_Call:
		return nil, nil, false
	case edge.UnaryExpr_X:
		if cur.Parent().Node().(*ast.UnaryExpr).Op == token.AND {
			return nil, nil, false
		}
	}
	for c := range cur.Enclosing((*ast.FuncDecl)(nil)) {
		decl := c.Node().(*ast.FuncDecl)
		obj, _ := info.Defs[decl.Name].(*types.Func)
		if obj == nil || decl.Body == nil || start < decl.Body.Pos() || decl.Name.Name == "main" || decl.Name.Name == "init" || isTest(f.pgf.URI) && isTestFunction(decl.Name.Name) {
			break
		}
		return &funcDecl{f, decl.Name, decl.Type, decl.Body, obj}, e, true
	}
	return nil, nil, false
}

// introduceParameter makes a value inside a function a parameter, which every call gives.
func (c *changeSet) introduceParameter(f *changeFile, start, end token.Pos, name string) ([]protocol.DocumentChange, error) {
	d, e, ok := f.value(start, end)
	if !ok {
		return nil, fmt.Errorf("there is no value here that could be a parameter")
	}
	if !identifier.MatchString(name) || token.IsKeyword(name) {
		return nil, fmt.Errorf("`%s` is not a name", name)
	}
	info := f.pkg.TypesInfo()
	var local error
	ast.Inspect(e, func(n ast.Node) bool {
		if id, ok := n.(*ast.Ident); ok && local == nil {
			o := info.Uses[id]
			if o != nil && o.Pkg() == f.pkg.Types() && o.Pos() >= d.typ.Pos()-1 && o.Pos() < d.body.End() && !(e.Pos() <= o.Pos() && o.Pos() < e.End()) {
				local = fmt.Errorf("the value depends on `%s`, which callers don't have", id.Name)
			}
			if recv := d.obj.Signature().Recv(); recv != nil && o == recv {
				local = fmt.Errorf("the value depends on `%s`, which callers don't have", id.Name)
			}
		}
		return true
	})
	if local != nil {
		return nil, local
	}
	t := types.Default(info.TypeOf(e))
	if err := f.writable(t, false); err != nil {
		return nil, err
	}
	for id, o := range info.Defs {
		if o != nil && id.Name == name && d.typ.Pos() <= id.Pos() && id.Pos() < d.body.End() {
			return nil, fmt.Errorf("`%s` is already a name at %s", name, c.at(f, id.Pos()))
		}
	}
	slots := oldSlots(f, d.typ.Params)
	if len(slots) > 0 && slots[0].name == "" {
		return nil, fmt.Errorf("the parameters of `%s` have no names; give them some first", d.name.Name)
	}
	add := slot{name: name, text: types.TypeString(t, f.qualifier(d.typ.Pos()))}
	i := len(slots)
	if d.obj.Signature().Variadic() {
		i--
	}
	var parts []string
	for j, s := range slots {
		if j == i {
			parts = append(parts, add.name+" "+add.text+" = "+f.source(e.Pos(), e.End()))
		}
		parts = append(parts, s.name+" "+s.text)
	}
	if i == len(slots) {
		parts = append(parts, add.name+" "+add.text+" = "+f.source(e.Pos(), e.End()))
	}
	text := "(" + strings.Join(parts, ", ") + ")"
	if r := d.typ.Results; r != nil {
		text += " " + f.source(r.Pos(), r.End())
	}
	loc, err := d.location()
	if err != nil {
		return nil, err
	}
	f.replace(e.Pos(), e.End(), name)
	return c.changeSignature(loc, text, nil)
}

// encapsulated returns the field that is declared at a name, and its type, if methods could stand for it.
func encapsulated(f *changeFile, cur inspector.Cursor, id *ast.Ident) (*types.Var, *ast.TypeSpec, bool) {
	v, ok := f.pkg.TypesInfo().Defs[id].(*types.Var)
	if !ok || !v.IsField() || v.Embedded() || cur.ParentEdgeKind() != edge.Field_Names {
		return nil, nil, false
	}
	s := cur.Parent().Parent().Parent() // names, fields, struct
	if !is[*ast.StructType](s.Node()) || s.ParentEdgeKind() != edge.TypeSpec_Type || !f.topLevel(s.Parent()) {
		return nil, nil, false
	}
	spec := s.Parent().Node().(*ast.TypeSpec)
	return v, spec, !spec.Assign.IsValid() && !holdsLock(v.Type(), nil)
}

// tagBeside returns the first tag in the struct of a field, "" if there is none.
func tagBeside(cur inspector.Cursor) string {
	for _, fl := range cur.Parent().Parent().Node().(*ast.FieldList).List {
		if fl.Tag != nil {
			return fl.Tag.Value
		}
	}
	return ""
}

// holdsLock reports whether a value may not be copied, since it is or contains something with a Lock
// method for its pointer, such as sync.Mutex, sync.Once and the types of sync/atomic.
func holdsLock(t types.Type, seen map[types.Type]bool) bool {
	if seen[t] {
		return false
	}
	if seen == nil {
		seen = make(map[types.Type]bool)
	}
	seen[t] = true
	switch u := t.Underlying().(type) {
	case *types.Array:
		return holdsLock(u.Elem(), seen)
	case *types.Struct:
		has := func(t types.Type, name string) bool {
			for sel := range types.NewMethodSet(t).Methods() {
				if sel.Obj().Name() == name && sel.Obj().(*types.Func).Signature().Params().Len() == 0 {
					return true
				}
			}
			return false
		}
		if p := types.NewPointer(t); has(p, "Lock") && has(p, "Unlock") && !has(t, "Lock") {
			return true
		}
		for f := range u.Fields() {
			if holdsLock(f.Type(), seen) {
				return true
			}
		}
	}
	return false
}

// encapsulate gives a field a method to read it and one to set it. An exported field is no longer
// exported then, and other packages use the methods.
func (c *changeSet) encapsulate(f *changeFile, cur inspector.Cursor, id *ast.Ident, param string) ([]protocol.DocumentChange, error) {
	v, spec, ok := encapsulated(f, cur, id)
	if !ok {
		return nil, fmt.Errorf("`%s` is not a field that methods could stand for", id.Name)
	}
	get, set, _ := strings.Cut(param, ",")
	get, set = strings.TrimSpace(get), strings.TrimSpace(set)
	named, ok := f.pkg.TypesInfo().Defs[spec.Name].Type().(*types.Named)
	if !ok {
		return nil, fmt.Errorf("`%s` can't have methods", spec.Name.Name)
	}
	field := id.Name
	if id.IsExported() {
		field = lowered(field)
		if token.IsKeyword(field) {
			field += "_"
		}
	}
	for _, n := range []string{get, set, field} {
		if n == "" && n == set || n == id.Name && n == field {
			continue
		}
		if !identifier.MatchString(n) || token.IsKeyword(n) {
			return nil, fmt.Errorf("`%s` is not a name", n)
		}
		if o, _, _ := types.LookupFieldOrMethod(named, true, f.pkg.Types(), n); o != nil && o != v {
			return nil, fmt.Errorf("`%s` has a `%s` already", spec.Name.Name, n)
		}
	}
	if get == field {
		return nil, fmt.Errorf("the method can't have the name of the field, `%s`", field)
	}
	if id.IsExported() {
		if tag := tagBeside(cur); tag != "" {
			return nil, fmt.Errorf("`%s` has the tag %s, and encoders see only exported fields", spec.Name.Name, tag)
		}
		loc, err := f.pgf.NodeLocation(id)
		if err != nil {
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
		refs = slices.DeleteFunc(refs, func(r protocol.Location) bool { return !strings.HasSuffix(string(r.URI), ".go") }) // {{.Count}} finds the method
		for _, r := range refs {
			uris = append(uris, r.URI)
		}
		if err := c.load(uris); err != nil {
			return nil, err
		}
		for _, r := range refs {
			g, err := c.file(r.URI)
			if err != nil {
				return nil, err
			}
			at, use, ok := g.identAt(r.Range)
			if !ok {
				continue // in the text of a template
			}
			if g.pkg.Metadata().PkgPath == f.pkg.Metadata().PkgPath {
				g.replace(use.Pos(), use.End(), field)
				continue
			}
			if err := c.throughMethods(g, at, get, set); err != nil {
				return nil, err
			}
		}
		f.replace(id.Pos(), id.End(), field)
	}
	// The methods.
	recvName, pointer := "", set != "" || named.NumMethods() == 0
	for m := range named.Methods() {
		r := m.Signature().Recv()
		pointer = pointer || isPointer(r.Type())
		if r.Name() != "" && r.Name() != "_" {
			recvName = r.Name()
		}
	}
	if recvName == "" {
		recvName = withFirst(spec.Name.Name, unicode.ToLower)[:1]
		if r, n := utf8.DecodeRuneInString(spec.Name.Name); n > 1 {
			recvName = string(unicode.ToLower(r))
		}
	}
	recv := spec.Name.Name
	if spec.TypeParams != nil {
		var names []string
		for _, fl := range spec.TypeParams.List {
			for _, n := range fl.Names {
				names = append(names, n.Name)
			}
		}
		recv += "[" + strings.Join(names, ", ") + "]"
	}
	if pointer {
		recv = "*" + recv
	}
	fl := cur.Parent().Node().(*ast.Field)
	typ := f.source(fl.Type.Pos(), fl.Type.End())
	value := lowered(id.Name)
	if value == recvName || token.IsKeyword(value) {
		value = "value"
	}
	text := fmt.Sprintf("\n\n// %s returns the %s.\nfunc (%s %s) %s() %s { return %s.%s }\n", get, words(id.Name), recvName, recv, get, typ, recvName, field)
	if set != "" {
		text += fmt.Sprintf("\n// %s sets the %s.\nfunc (%s %s) %s(%s %s) { %s.%s = %s }\n", set, words(id.Name), recvName, recv, set, value, typ, recvName, field, value)
	}
	_, end := topDecl(cur)
	f.replace(end, end, text)
	return c.changes()
}

// words writes a name as words: maxRetryCount -> max retry count.
func words(name string) string {
	var out strings.Builder
	runes := []rune(name)
	for i, r := range runes {
		if i > 0 && unicode.IsUpper(r) && (unicode.IsLower(runes[i-1]) || i+1 < len(runes) && unicode.IsLower(runes[i+1])) {
			out.WriteByte(' ')
		}
		if unicode.IsUpper(r) && (i+1 == len(runes) || !unicode.IsUpper(runes[i+1])) && (i == 0 || !unicode.IsUpper(runes[i-1])) {
			r = unicode.ToLower(r)
		}
		out.WriteRune(r)
	}
	return out.String()
}

// throughMethods changes a use of a field in another package.
func (c *changeSet) throughMethods(g *changeFile, at inspector.Cursor, get, set string) error {
	where := c.at(g, at.Node().Pos())
	if at.ParentEdgeKind() != edge.SelectorExpr_Sel {
		return fmt.Errorf("%s sets the field in a literal, which other packages can't do any more; use a constructor there first", where)
	}
	sel := at.Parent()
	x := sel.Node().(*ast.SelectorExpr)
	outer := sel
	for outer.ParentEdgeKind() == edge.ParenExpr_X {
		outer = outer.Parent()
	}
	need := func() error {
		if set == "" {
			return fmt.Errorf("%s sets the field, so it needs a method for that; give both names, as in `Count, SetCount`", where)
		}
		if hasEffects(g.pkg.TypesInfo(), x.X) {
			return fmt.Errorf("%s calls something to get at the field; assign it to a variable first", where)
		}
		return nil
	}
	read := func() string { return g.text(x.X.Pos(), x.X.End()) + "." + get + "()" }
	switch outer.ParentEdgeKind() {
	case edge.AssignStmt_Lhs:
		s := outer.Parent().Node().(*ast.AssignStmt)
		if len(s.Lhs) != 1 || outer.Parent().ParentEdgeKind() == edge.TypeSwitchStmt_Assign {
			return fmt.Errorf("%s sets several things at once; split that first", where)
		}
		if s.Tok != token.ASSIGN {
			if err := need(); err != nil {
				return err
			}
		} else if set == "" {
			return need()
		}
		g.rewrites = append(g.rewrites, rewrite{s.Pos(), s.End(), func() string {
			value := g.text(s.Rhs[0].Pos(), s.Rhs[0].End())
			if s.Tok != token.ASSIGN {
				op := strings.TrimSuffix(s.Tok.String(), "=")
				if is[*ast.BinaryExpr](s.Rhs[0]) {
					value = "(" + value + ")"
				}
				value = read() + " " + op + " " + value
			}
			return g.text(x.X.Pos(), x.X.End()) + "." + set + "(" + value + ")"
		}})
		return nil
	case edge.IncDecStmt_X:
		if err := need(); err != nil {
			return err
		}
		s := outer.Parent().Node().(*ast.IncDecStmt)
		op := " + 1"
		if s.Tok == token.DEC {
			op = " - 1"
		}
		g.rewrites = append(g.rewrites, rewrite{s.Pos(), s.End(), func() string {
			return g.text(x.X.Pos(), x.X.End()) + "." + set + "(" + read() + op + ")"
		}})
		return nil
	case edge.RangeStmt_Key, edge.RangeStmt_Value:
		return fmt.Errorf("%s sets the field in each round of a loop; use a variable there first", where)
	case edge.UnaryExpr_X:
		if outer.Parent().Node().(*ast.UnaryExpr).Op == token.AND {
			return fmt.Errorf("%s takes the address of the field, which a method can't give", where)
		}
	}
	g.replace(x.Sel.Pos(), x.Sel.End(), get+"()")
	return nil
}
