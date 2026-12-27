// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/scanner"
	"go/token"
	"go/types"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/astutil"
)

// This file changes signatures. The new one is given as Go text in which every added parameter or
// result has a value, which existing calls pass and existing return statements return:
//
//	(ctx context.Context = context.TODO(), id int) (string, error = nil)
//
// Gopls can only remove and reorder parameters of a single function (change_signature.go). Here
// the interface methods that a method implements, and their other implementations, change too.

// A slot is one parameter or result of a signature.
type slot struct {
	name  string // "" or "_" if it has none
	typ   ast.Expr
	text  string // of typ
	value string // for existing calls or returns, if the slot is new
	old   int    // index in the old signature, or -1
}

func (s slot) blank() bool { return s.name == "" || s.name == "_" }

func parseExprText(src string) (ast.Expr, int, error) {
	fset := token.NewFileSet()
	e, err := parser.ParseExprFrom(fset, "", src, parser.SkipObjectResolution)
	if err != nil {
		var list scanner.ErrorList
		if errors.As(err, &list) && len(list) > 0 {
			err = errors.New(list[0].Msg)
		}
		return nil, 0, err
	}
	return e, fset.File(e.Pos()).Base(), nil
}

// parseSignature reads "(params) results" with values. It returns the slots and the same text
// without the values.
func parseSignature(src string) (params, results []slot, paramText, resultText string, err error) {
	fail := func(format string, args ...any) error {
		return fmt.Errorf("not a signature like `(ctx context.Context = context.TODO(), id int) error`: "+format, args...)
	}
	src = strings.TrimPrefix(strings.TrimSpace(src), "func")
	src = strings.TrimSpace(src)
	if !strings.HasPrefix(src, "(") {
		return nil, nil, "", "", fail("it has to start with `(`")
	}
	// Take out "= value" of each slot: from a top-level "=" to the "," or ")" that ends the slot.
	var (
		fset   = token.NewFileSet()
		tf     = fset.AddFile("", -1, len(src))
		sc     scanner.Scanner
		depth  int
		clean  strings.Builder
		values [2][]string // per list, per slot
		list   = -1
		at     int
		eq     = -1
	)
	sc.Init(tf, []byte(src), nil, 0)
	for {
		pos, tok, lit := sc.Scan()
		if tok == token.EOF || tok == token.SEMICOLON && lit == "\n" {
			break
		}
		off := tf.Offset(pos)
		ends := func() {
			value := ""
			if eq >= 0 {
				value = strings.TrimSpace(src[eq+1 : off])
				at, eq = off, -1
			}
			values[list] = append(values[list], value)
		}
		switch tok {
		case token.LPAREN, token.LBRACK, token.LBRACE:
			if depth == 0 && tok == token.LPAREN && list < 1 {
				list++
			}
			depth++
		case token.RPAREN, token.RBRACK, token.RBRACE:
			depth--
			if depth == 0 && list >= 0 && tok == token.RPAREN {
				ends()
			}
		case token.COMMA:
			if depth == 1 && list >= 0 {
				ends()
			}
		case token.ASSIGN:
			if depth == 1 && eq < 0 {
				clean.WriteString(strings.TrimRight(src[at:off], " \t\n"))
				eq = off
			}
		}
	}
	if eq >= 0 {
		return nil, nil, "", "", fail("a value without an end")
	}
	clean.WriteString(src[at:])
	text := clean.String()
	expr, base, perr := parseExprText("func" + text)
	if perr != nil {
		return nil, nil, "", "", fail("%v", perr)
	}
	ft, ok := expr.(*ast.FuncType)
	if !ok {
		return nil, nil, "", "", fail("there is something after it")
	}
	cut := func(start, end token.Pos) string {
		return ("func" + text)[int(start)-base : int(end)-base]
	}
	read := func(fields *ast.FieldList, values []string) []slot {
		var out []slot
		for id, f := range astutil.Fields(fields) {
			s := slot{typ: f.Type, text: cut(f.Type.Pos(), f.Type.End()), old: -1}
			if id != nil {
				s.name = id.Name
			}
			if len(out) < len(values) {
				s.value = values[len(out)]
			}
			out = append(out, s)
		}
		return out
	}
	params = read(ft.Params, values[0])
	paramText = cut(ft.Params.Pos(), ft.Params.End())
	if ft.Results != nil {
		var v []string
		if ft.Results.Opening.IsValid() {
			v = values[1]
		}
		results = read(ft.Results, v)
		resultText = cut(ft.Results.Pos(), ft.Results.End())
	}
	return params, results, paramText, resultText, nil
}

// oldSlots lists the slots of a declared signature.
func oldSlots(f *changeFile, fields *ast.FieldList) []slot {
	var out []slot
	for id, field := range astutil.Fields(fields) {
		s := slot{typ: field.Type, text: f.source(field.Type.Pos(), field.Type.End()), old: len(out)}
		if id != nil {
			s.name = id.Name
		}
		out = append(out, s)
	}
	return out
}

// match finds for each new slot the old one it stands for: by name, and where there are no names
// by type, in order. What matches nothing is new and needs a value.
func match(new, old []slot, what string) error {
	used := make([]bool, len(old))
	for i := range new {
		if new[i].blank() {
			continue
		}
		for j := range old {
			if !used[j] && old[j].name == new[i].name {
				new[i].old, used[j] = j, true
				break
			}
		}
	}
	for i := range new {
		if new[i].old >= 0 || new[i].value != "" {
			continue
		}
		for j := range old {
			// A name on one side only is a name added or taken away.
			if !used[j] && old[j].text == new[i].text && (old[j].blank() || new[i].blank()) {
				new[i].old, used[j] = j, true
				break
			}
		}
	}
	// The same number without names: types changed in place.
	if len(new) == len(old) {
		for i := range new {
			if new[i].old < 0 && new[i].value == "" && !used[i] && new[i].blank() && old[i].blank() {
				new[i].old, used[i] = i, true
			}
		}
	}
	for i, s := range new {
		if s.old >= 0 {
			if s.value != "" {
				return fmt.Errorf("the %s `%s` exists already, so it can't be given a value", what, s.name)
			}
			continue
		}
		if s.value == "" {
			if _, variadic := s.typ.(*ast.Ellipsis); variadic && i == len(new)-1 {
				continue // nothing is passed for it
			}
			where := "calls pass"
			if what == "result" {
				where = "return statements return"
			}
			name := strings.TrimSpace(s.name + " " + s.text)
			return fmt.Errorf("the new %s `%s` needs a value that existing %s, as in `%s = nil`; to change a name, use rename", what, name, where, name)
		}
	}
	return nil
}

func same(new, old []slot) bool {
	if len(new) != len(old) {
		return false
	}
	for i, s := range new {
		if s.old != i {
			return false
		}
	}
	return true
}

// A funcDecl is a declaration of a function, a method or an interface method.
type funcDecl struct {
	f    *changeFile
	name *ast.Ident
	typ  *ast.FuncType
	body *ast.BlockStmt // nil in an interface
	obj  *types.Func
}

func funcDeclAt(f *changeFile, rng protocol.Range) (*funcDecl, bool) {
	cur, id, ok := f.identAt(rng)
	if !ok {
		return nil, false
	}
	obj, ok := f.pkg.TypesInfo().Defs[id].(*types.Func)
	if !ok {
		return nil, false
	}
	switch p := cur.Parent().Node().(type) {
	case *ast.FuncDecl:
		if p.Name == id {
			return &funcDecl{f, id, p.Type, p.Body, obj}, true
		}
	case *ast.Field:
		if t, ok := p.Type.(*ast.FuncType); ok {
			return &funcDecl{f, id, t, nil, obj}, true
		}
	}
	return nil, false
}

// isBodyless reports whether a function is implemented outside of Go.
func (d *funcDecl) isBodyless() bool {
	recv := d.obj.Signature().Recv()
	return d.body == nil && (recv == nil || !types.IsInterface(recv.Type()))
}

// scopePos is a place where the declaration's type parameters are in scope.
func (d *funcDecl) scopePos() token.Pos {
	if d.body != nil {
		return d.body.Lbrace
	}
	return d.typ.End()
}

func (d *funcDecl) location() (protocol.Location, error) { return d.f.pgf.NodeLocation(d.name) }

// signatureText is what the user edits.
func (d *funcDecl) signatureText() string {
	text := d.f.source(d.typ.Params.Pos(), d.typ.Params.End())
	if d.typ.Results != nil {
		text += " " + d.f.source(d.typ.Results.Pos(), d.typ.Results.End())
	}
	return text
}

// family returns the declaration and all others that must keep the same signature: the interface
// methods it implements, their other implementations, and so on.
func (c *changeSet) family(d *funcDecl) ([]*funcDecl, error) {
	out := []*funcDecl{d}
	if d.obj.Signature().Recv() == nil {
		return out, nil
	}
	mine := make(map[protocol.DocumentURI]bool)
	mps, err := c.snapshot.WorkspaceMetadata(c.ctx)
	if err != nil {
		return nil, err
	}
	for _, mp := range mps {
		for _, uri := range mp.CompiledGoFiles {
			mine[uri] = true
		}
	}
	first, err := d.location()
	if err != nil {
		return nil, err
	}
	seen := map[protocol.Location]bool{first: true}
	for todo := []protocol.Location{first}; len(todo) > 0; todo = todo[1:] {
		fh, err := c.snapshot.ReadFile(c.ctx, todo[0].URI)
		if err != nil {
			return nil, err
		}
		found, err := Implementation(c.ctx, c.snapshot, fh, todo[0].Range)
		if err != nil {
			return nil, err
		}
		promoted, err := c.promoted(todo[0])
		if err != nil {
			return nil, err
		}
		for _, loc := range append(found, promoted...) {
			if seen[loc] {
				continue
			}
			seen[loc] = true
			if !mine[loc.URI] {
				return nil, fmt.Errorf("`%s` belongs to an interface outside this project (%s:%d), so its signature can't change", d.name.Name, c.show(loc.URI), loc.Range.Start.Line+1)
			}
			f, err := c.file(loc.URI)
			if err != nil {
				return nil, err
			}
			o, ok := funcDeclAt(f, loc.Range)
			if !ok {
				return nil, fmt.Errorf("`%s` is also provided by %s:%d, which is not a plain method", d.name.Name, c.show(loc.URI), loc.Range.Start.Line+1)
			}
			out = append(out, o)
			todo = append(todo, loc)
		}
	}
	return out, nil
}

// promoted returns the interface methods that a method implements only for types that embed its
// receiver. Implementation doesn't know about those.
func (c *changeSet) promoted(method protocol.Location) ([]protocol.Location, error) {
	f, err := c.file(method.URI)
	if err != nil {
		return nil, err
	}
	d, ok := funcDeclAt(f, method.Range)
	if !ok {
		return nil, nil
	}
	recv := receiverType(d.obj)
	if recv == nil {
		return nil, nil
	}
	first, err := ObjectLocation(c.ctx, f.pkg.FileSet(), c.snapshot, recv.Origin().Obj())
	if err != nil {
		return nil, nil // an interface without a name
	}
	var out []protocol.Location
	seen := map[protocol.Location]bool{first: true}
	for todo := []protocol.Location{first}; len(todo) > 0; todo = todo[1:] {
		fh, err := c.snapshot.ReadFile(c.ctx, todo[0].URI)
		if err != nil {
			return nil, err
		}
		refs, err := References(c.ctx, c.snapshot, fh, todo[0].Range, false)
		if err != nil {
			return nil, err
		}
		for _, ref := range refs {
			loc, err := c.embeds(ref, method, d.name.Name)
			if err != nil {
				return nil, err
			}
			if loc == (protocol.Location{}) || seen[loc] {
				continue
			}
			seen[loc] = true
			todo = append(todo, loc)
			fh, err := c.snapshot.ReadFile(c.ctx, loc.URI)
			if err != nil {
				return nil, err
			}
			interfaces, err := Implementation(c.ctx, c.snapshot, fh, loc.Range)
			if err != nil {
				return nil, err
			}
			for _, i := range interfaces {
				g, err := c.file(i.URI)
				if err != nil {
					return nil, err
				}
				_, id, ok := g.identAt(i.Range)
				if !ok {
					continue
				}
				tn, ok := g.pkg.TypesInfo().Defs[id].(*types.TypeName)
				if !ok {
					continue
				}
				m, _, _ := types.LookupFieldOrMethod(tn.Type(), false, d.obj.Pkg(), d.name.Name)
				if m == nil {
					continue
				}
				at, err := ObjectLocation(c.ctx, g.pkg.FileSet(), c.snapshot, m)
				if err != nil {
					return nil, err
				}
				if at != method && !slices.Contains(out, at) {
					out = append(out, at)
				}
			}
		}
	}
	return out, nil
}

// embeds returns the name of the struct type that ref embeds a type in, if the struct gets the
// method from it.
func (c *changeSet) embeds(ref, method protocol.Location, name string) (none protocol.Location, err error) {
	f, err := c.file(ref.URI)
	if err != nil {
		return none, err
	}
	cur, _, ok := f.identAt(ref.Range)
	if !ok {
		return none, nil
	}
	for {
		switch p := cur.Parent().Node().(type) {
		case *ast.StarExpr, *ast.SelectorExpr, *ast.IndexExpr, *ast.IndexListExpr:
			cur = cur.Parent()
			continue
		case *ast.Field:
			if len(p.Names) > 0 || p.Type != cur.Node() {
				return none, nil
			}
		default:
			return none, nil
		}
		break
	}
	// TypeSpec > StructType > FieldList > Field
	spec, ok := cur.Parent().Parent().Parent().Parent().Node().(*ast.TypeSpec)
	if !ok {
		return none, nil
	}
	if _, ok := spec.Type.(*ast.StructType); !ok {
		return none, nil
	}
	tn, ok := f.pkg.TypesInfo().Defs[spec.Name].(*types.TypeName)
	if !ok {
		return none, nil
	}
	m, _, _ := types.LookupFieldOrMethod(types.NewPointer(tn.Type()), false, tn.Pkg(), name)
	if m == nil {
		return none, nil
	}
	if at, err := ObjectLocation(c.ctx, f.pkg.FileSet(), c.snapshot, m); err != nil || at != method {
		return none, err
	}
	return f.pgf.NodeLocation(spec.Name)
}

// uses returns where the functions are used, declarations left out.
func (c *changeSet) uses(ds []*funcDecl) ([]protocol.Location, error) {
	declared := make(map[protocol.Location]bool)
	for _, d := range ds {
		loc, err := d.location()
		if err != nil {
			return nil, err
		}
		declared[loc] = true
	}
	seen := make(map[protocol.Location]bool)
	var out []protocol.Location
	for loc := range declared {
		fh, err := c.snapshot.ReadFile(c.ctx, loc.URI)
		if err != nil {
			return nil, err
		}
		refs, err := References(c.ctx, c.snapshot, fh, loc.Range, false)
		if err != nil {
			return nil, err
		}
		for _, r := range refs {
			if !declared[r] && !seen[r] {
				seen[r] = true
				out = append(out, r)
			}
		}
	}
	slices.SortFunc(out, protocol.CompareLocation)
	return out, nil
}

// SemadexChangeSignature gives the function at loc the signature in text.
func SemadexChangeSignature(ctx context.Context, snapshot *cache.Snapshot, loc protocol.Location, text string) ([]protocol.DocumentChange, error) {
	return newChangeSet(ctx, snapshot).changeSignature(loc, text, nil)
}

// calledByGoTest matches the names of functions that go test looks for.
var calledByGoTest = regexp.MustCompile(`^(Test|Benchmark|Fuzz|Example)($|\P{Ll})`)

// SemadexReorder changes the function around rng to have only those of its parameters, in that order.
func SemadexReorder(ctx context.Context, snapshot *cache.Snapshot, pgf *parsego.File, rng protocol.Range, order []int) ([]protocol.DocumentChange, error) {
	info := findParam(pgf, rng)
	if info == nil || info.decl == nil {
		return nil, fmt.Errorf("there is no function declared here")
	}
	decl := info.decl
	loc, err := pgf.NodeLocation(decl.Name)
	if err != nil {
		return nil, err
	}
	c := newChangeSet(ctx, snapshot)
	f, err := c.file(loc.URI)
	if err != nil {
		return nil, err
	}
	d, ok := funcDeclAt(f, loc.Range)
	if !ok {
		return nil, fmt.Errorf("there is no function declared here")
	}
	old := oldSlots(f, d.typ.Params)
	var params strings.Builder
	for n, i := range order {
		if i < 0 || i >= len(old) {
			return nil, fmt.Errorf("`%s` has no parameter %d", decl.Name.Name, i+1)
		}
		params.WriteString(old[i].name)
		if n+1 == len(order) || old[i].name == "" || old[i].text != old[order[n+1]].text { // else as in `a, b int`
			params.WriteString(" " + old[i].text)
		}
		if n+1 < len(order) {
			params.WriteString(", ")
		}
	}
	text := "(" + params.String() + ")"
	if r := d.typ.Results; r != nil {
		text += " " + f.source(r.Pos(), r.End())
	}
	return c.changeSignature(loc, text, order)
}

// changeSignature gives the function the signature. If order is given, it says which old parameter each
// new one is.
func (c *changeSet) changeSignature(loc protocol.Location, text string, order []int) ([]protocol.DocumentChange, error) {
	f, err := c.file(loc.URI)
	if err != nil {
		return nil, err
	}
	d, ok := funcDeclAt(f, loc.Range)
	if !ok {
		return nil, fmt.Errorf("there is no function declared here")
	}
	params, results, paramText, resultText, err := parseSignature(text)
	if err != nil {
		return nil, err
	}
	oldParams, oldResults := oldSlots(f, d.typ.Params), oldSlots(f, d.typ.Results)
	if order != nil {
		for i, old := range order {
			params[i].old = old
		}
	} else if err := match(params, oldParams, "parameter"); err != nil {
		return nil, err
	}
	if err := match(results, oldResults, "result"); err != nil {
		return nil, err
	}
	if n := d.obj.Signature(); n.Variadic() {
		last := len(oldParams) - 1
		for i, p := range params {
			if _, still := p.typ.(*ast.Ellipsis); p.old == last && (!still || i != len(params)-1) {
				return nil, fmt.Errorf("`%s` takes any number of arguments, which has to stay so and stay last", p.name)
			}
		}
	}
	if d.obj.Signature().Recv() == nil && (d.name.Name == "main" && f.pkg.Metadata().Name == "main" || d.name.Name == "init") {
		return nil, fmt.Errorf("the signature of `%s` is given by Go", d.name.Name)
	}
	if d.obj.Signature().Recv() == nil && isTest(f.pgf.URI) && calledByGoTest.MatchString(d.name.Name) {
		return nil, fmt.Errorf("the signature of `%s` is given by go test", d.name.Name)
	}
	ds, err := c.family(d)
	if err != nil {
		return nil, err
	}
	for _, o := range ds {
		if o.isBodyless() {
			return nil, fmt.Errorf("the body of `%s` is outside Go, in assembly or behind a directive, and would read its parameters from the wrong places", o.name.Name)
		}
	}
	uses, err := c.uses(ds)
	if err != nil {
		return nil, err
	}
	var decls []protocol.Location
	for _, o := range ds {
		loc, err := o.location()
		if err != nil {
			return nil, err
		}
		decls = append(decls, loc)
	}
	if err := c.inTemplate(fmt.Sprintf("a template calls `%s`,", d.name.Name), decls...); err != nil {
		return nil, err
	}
	var uris []protocol.DocumentURI
	for _, u := range uses {
		uris = append(uris, u.URI)
	}
	if err := c.load(uris); err != nil {
		return nil, err
	}
	s := &signatureChange{c: c, d: d, params: params, results: results, oldParams: oldParams, oldResults: oldResults,
		keepParams: same(params, oldParams), keepResults: same(results, oldResults), ds: ds, passed: make(map[*ast.CallExpr]bool)}
	for _, u := range uses {
		if err := s.use(u); err != nil {
			return nil, err
		}
	}
	if err := s.liftAll(); err != nil {
		return nil, err
	}
	for _, o := range ds {
		if err := s.declaration(o, paramText, resultText); err != nil {
			return nil, err
		}
	}
	return c.changes()
}

type signatureChange struct {
	c                       *changeSet
	d                       *funcDecl
	params, results         []slot
	oldParams, oldResults   []slot
	keepParams, keepResults bool // same slots in the same order
	ds                      []*funcDecl
	lifts                   []*lift
	passed                  map[*ast.CallExpr]bool // calls whose results a function of ds returns as they are
	taken                   map[ast.Node]map[string]bool
}

func (s *signatureChange) written(src string) located {
	return located{s.c, s.d.f, s.d.scopePos(), src}
}

func isTypeParam(o types.Object) bool {
	t, ok := o.(*types.TypeName)
	return ok && is[*types.TypeParam](t.Type())
}

func (s *signatureChange) declaration(o *funcDecl, paramText, resultText string) error {
	info := o.f.pkg.TypesInfo()
	// Nothing may still use what goes away.
	gone := func(fields *ast.FieldList, new []slot, what string) error {
		kept := make(map[int]bool)
		for _, n := range new {
			kept[n.old] = true
		}
		i := 0
		for id := range astutil.Fields(fields) {
			if id != nil && !kept[i] && o.body != nil {
				obj := info.Defs[id]
				for use, u := range info.Uses {
					if u == obj && obj != nil {
						return fmt.Errorf("the %s `%s` is still used at %s", what, id.Name, s.c.at(o.f, use.Pos()))
					}
				}
			}
			i++
		}
		return nil
	}
	if err := gone(o.typ.Params, s.params, "parameter"); err != nil {
		return err
	}
	if err := gone(o.typ.Results, s.results, "result"); err != nil {
		return err
	}
	// Neither may a new name mean something else inside.
	if o.body != nil {
		scope := info.Scopes[o.typ]
		for _, n := range slices.Concat(s.params, s.results) {
			if n.old >= 0 || n.blank() {
				continue
			}
			if scope != nil && scope.Lookup(n.name) != nil {
				return fmt.Errorf("`%s` is already a name at %s", n.name, s.c.at(o.f, scope.Lookup(n.name).Pos()))
			}
			for use, u := range info.Uses {
				if use.Name == n.name && use.Pos() > o.body.Pos() && use.End() < o.body.End() && u.Parent() != nil && (u.Parent() == o.f.pkg.Types().Scope() || u.Parent() == types.Universe || is[*types.PkgName](u)) {
					return fmt.Errorf("the new name `%s` would hide what %s uses", n.name, s.c.at(o.f, use.Pos()))
				}
			}
		}
	}
	at := o.typ.Pos()
	write := func(fields *ast.FieldList, new []slot, given string) (string, error) {
		if o == s.d {
			// The user's own text, with imports for new types.
			for _, n := range new {
				if _, err := s.written(strings.TrimPrefix(n.text, "...")).in(o.f, at, isLocalType); err != nil {
					return "", err
				}
			}
			return given, nil
		}
		old := oldSlots(o.f, fields)
		named := len(old) == 0 || old[0].name != ""
		var list []slot
		for _, n := range new {
			w := slot{name: n.name}
			if n.old >= 0 {
				w = old[n.old]
				if n.text == s.oldOf(fields, o)[n.old].text {
					list = append(list, w)
					continue
				}
			}
			dots := ""
			src := n.text
			if t, ok := strings.CutPrefix(src, "..."); ok {
				dots, src = "...", t
			}
			t, err := s.written(src).in(o.f, at, isTypeParam)
			if err != nil {
				return "", err
			}
			w.text = dots + t
			list = append(list, w)
		}
		if len(old) == 0 {
			named = slices.ContainsFunc(list, func(w slot) bool { return w.name != "" })
		}
		var out []string
		for i, w := range list {
			switch {
			case !named:
				out = append(out, w.text)
			case i+1 < len(list) && list[i+1].text == w.text:
				out = append(out, orBlank(w.name))
			default:
				out = append(out, orBlank(w.name)+" "+w.text)
			}
		}
		return "(" + strings.Join(out, ", ") + ")", nil
	}
	params, err := write(o.typ.Params, s.params, paramText)
	if err != nil {
		return err
	}
	o.f.replace(o.typ.Params.Pos(), o.typ.Params.End(), params)
	if o.typ.Results != nil || len(s.results) > 0 {
		results, err := write(o.typ.Results, s.results, resultText)
		if err != nil {
			return err
		}
		if len(s.results) == 1 && !strings.Contains(results, " ") {
			results = strings.TrimSuffix(strings.TrimPrefix(results, "("), ")")
		}
		if len(s.results) == 0 {
			results = ""
		}
		if o.typ.Results != nil {
			o.f.replace(o.typ.Results.Pos(), o.typ.Results.End(), results)
		} else {
			o.f.replace(o.typ.Params.End(), o.typ.Params.End(), " "+results)
		}
	}
	if o.body != nil && !s.keepResults {
		return s.returns(o)
	}
	return nil
}

func isLocalType(o types.Object) bool { return is[*types.TypeName](o) }

func (s *signatureChange) oldOf(fields *ast.FieldList, o *funcDecl) []slot {
	if fields == o.typ.Params {
		return s.oldParams
	}
	return s.oldResults
}

func orBlank(name string) string {
	if name == "" {
		return "_"
	}
	return name
}

// returns changes the return statements of a function whose results changed.
func (s *signatureChange) returns(o *funcDecl) error {
	var failed error
	ast.Inspect(o.body, func(n ast.Node) bool {
		if failed != nil {
			return false
		}
		if is[*ast.FuncLit](n) {
			return false
		}
		r, ok := n.(*ast.ReturnStmt)
		if !ok {
			return true
		}
		if len(r.Results) == 0 && len(s.oldResults) > 0 {
			if slices.ContainsFunc(s.results, func(n slot) bool { return n.old < 0 && n.blank() }) {
				failed = fmt.Errorf("%s returns without values, so give the new result a name", s.c.at(o.f, r.Pos()))
			}
			return true // named results
		}
		if len(r.Results) == 1 {
			if call, ok := ast.Unparen(r.Results[0]).(*ast.CallExpr); ok && s.passed[call] {
				return true
			}
		}
		var names []string // for the results of another call
		if len(r.Results) != len(s.oldResults) {
			cur, ok := o.f.pgf.Cursor().FindNode(r)
			if !ok || !inList(cur) {
				failed = fmt.Errorf("%s returns the results of another call directly; assign them to variables first", s.c.at(o.f, r.Pos()))
				return false
			}
			left := make([]string, len(s.oldResults))
			for i := range s.oldResults {
				left[i] = "_"
				if slices.ContainsFunc(s.results, func(n slot) bool { return n.old == i }) {
					left[i] = s.fresh(o.f, cur, s.oldResults[i])
				}
			}
			names = left
			o.f.rewrites = append(o.f.rewrites, rewrite{r.Pos(), r.Pos(), func() string {
				e := r.Results[0]
				tok := ":="
				if !slices.ContainsFunc(left, func(n string) bool { return n != "_" }) {
					tok = "="
				}
				return strings.Join(left, ", ") + " " + tok + " " + o.f.text(e.Pos(), e.End()) + "\n"
			}})
		}
		for i, e := range r.Results {
			if names == nil && !slices.ContainsFunc(s.results, func(n slot) bool { return n.old == i }) && hasEffects(o.f.pkg.TypesInfo(), e) {
				failed = fmt.Errorf("%s would lose the call in `%s`; move it to a statement first", s.c.at(o.f, r.Pos()), o.f.source(e.Pos(), e.End()))
				return false
			}
		}
		values := make([]string, len(s.results))
		for i, n := range s.results {
			if n.old < 0 {
				v, err := s.written(n.value).in(o.f, r.Pos(), nil)
				if err != nil {
					failed = err
					return false
				}
				values[i] = v
			}
		}
		o.f.rewrites = append(o.f.rewrites, rewrite{r.Pos(), r.End(), func() string {
			var out []string
			for i, n := range s.results {
				if n.old < 0 {
					out = append(out, values[i])
				} else if names != nil {
					out = append(out, names[n.old])
				} else {
					e := r.Results[n.old]
					out = append(out, o.f.text(e.Pos(), e.End()))
				}
			}
			return strings.TrimSpace("return " + strings.Join(out, ", "))
		}})
		return true
	})
	if failed == nil && len(s.oldResults) == 0 && len(s.results) > 0 {
		// The end of the body needs a return now.
		if list := o.body.List; len(list) == 0 || !terminates(list[len(list)-1]) {
			var out []string
			for _, n := range s.results {
				v, err := s.written(n.value).in(o.f, o.body.Rbrace, nil)
				if err != nil {
					return err
				}
				out = append(out, v)
			}
			o.f.replace(o.body.Rbrace, o.body.Rbrace, "\nreturn "+strings.Join(out, ", ")+"\n")
		}
	}
	return failed
}

func terminates(s ast.Stmt) bool {
	switch s := s.(type) {
	case *ast.ReturnStmt:
		return true
	case *ast.ExprStmt:
		call, ok := s.X.(*ast.CallExpr)
		if !ok {
			return false
		}
		id, ok := call.Fun.(*ast.Ident)
		return ok && id.Name == "panic"
	}
	return false
}

// hasEffects reports whether leaving out an expression could change what the program does.
func hasEffects(info *types.Info, e ast.Expr) bool {
	found := false
	ast.Inspect(e, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.CallExpr:
			tv := info.Types[n.Fun]
			if !tv.IsType() && (!tv.IsBuiltin() || mutatingBuiltin(n.Fun)) {
				found = true
			}
		case *ast.UnaryExpr:
			if n.Op == token.ARROW {
				found = true
			}
		}
		return !found
	})
	return found
}

func mutatingBuiltin(fun ast.Expr) bool {
	id, ok := ast.Unparen(fun).(*ast.Ident)
	if !ok {
		return false
	}
	switch id.Name {
	case "append", "copy", "delete", "close", "clear", "panic":
		return true
	}
	return false
}

// argEffect rates what computing e can do or depend on: 0 pure (literals, plain locals),
// 1 reads mutable state (fields, globals, pointers, slices/maps, addressed/captured locals),
// 2 may have side effects (calls, channel receives, mutating builtins).
func argEffect(info *types.Info, f *changeFile, curCall inspector.Cursor, e ast.Expr) int {
	if hasEffects(info, e) {
		return 2
	}
	level := 0
	var scope ast.Node
	ast.Inspect(e, func(n ast.Node) bool {
		if level == 1 {
			return false
		}
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.StarExpr, *ast.IndexExpr, *ast.SliceExpr:
			level = 1
		case *ast.SelectorExpr:
			if id, ok := n.X.(*ast.Ident); ok && is[*types.PkgName](info.Uses[id]) {
				if is[*types.Var](info.Uses[n.Sel]) {
					level = 1
				}
				return false
			}
			level = 1
		case *ast.Ident:
			v, ok := info.Uses[n].(*types.Var)
			if !ok {
				return true
			}
			if v.Parent() == f.pkg.Types().Scope() {
				level = 1
				return false
			}
			if scope == nil {
				scope = enclosingDecl(curCall)
			}
			if mutableLocal(info, scope, v) {
				level = 1
			}
		}
		return level == 0
	})
	return level
}

// mutableLocal reports whether a local variable could be mutated by a call (its address is taken
// or a closure in scope writes to it).
func mutableLocal(info *types.Info, scope ast.Node, v *types.Var) bool {
	if scope == nil {
		return true
	}
	found := false
	inClosure := 0
	ast.Inspect(scope, func(n ast.Node) bool {
		if found {
			return false
		}
		if n == nil {
			return false
		}
		switch n := n.(type) {
		case *ast.FuncLit:
			inClosure++
			ast.Inspect(n.Body, func(inner ast.Node) bool {
				if found {
					return false
				}
				switch s := inner.(type) {
				case *ast.AssignStmt:
					for _, lhs := range s.Lhs {
						if refersToVar(info, lhs, v) {
							found = true
						}
					}
				case *ast.IncDecStmt:
					if refersToVar(info, s.X, v) {
						found = true
					}
				case *ast.UnaryExpr:
					if s.Op == token.AND && refersToVar(info, s.X, v) {
						found = true
					}
				}
				return !found
			})
			inClosure--
			return false
		case *ast.UnaryExpr:
			if n.Op == token.AND && refersToVar(info, n.X, v) {
				found = true
			}
		}
		return !found
	})
	_ = inClosure
	return found
}

func refersToVar(info *types.Info, e ast.Expr, v *types.Var) bool {
	for {
		switch x := ast.Unparen(e).(type) {
		case *ast.Ident:
			return info.Uses[x] == v || info.Defs[x] == v
		case *ast.SelectorExpr:
			e = x.X
		case *ast.IndexExpr:
			e = x.X
		default:
			return false
		}
	}
}

// valueHasCall reports whether a parsed caller value expression contains a call or channel receive.
func valueHasCall(src string) bool {
	e, err := parser.ParseExpr(src)
	if err != nil {
		return true
	}
	found := false
	ast.Inspect(e, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.CallExpr:
			if !isPredeclaredConversion(n.Fun) {
				found = true
			}
		case *ast.UnaryExpr:
			if n.Op == token.ARROW {
				found = true
			}
		}
		return !found
	})
	return found
}

func isPredeclaredConversion(fun ast.Expr) bool {
	switch f := ast.Unparen(fun).(type) {
	case *ast.ArrayType, *ast.MapType, *ast.ChanType, *ast.FuncType, *ast.StructType, *ast.InterfaceType, *ast.StarExpr:
		return true
	case *ast.Ident:
		switch f.Name {
		case "any", "bool", "byte", "complex64", "complex128", "error", "float32", "float64",
			"int", "int8", "int16", "int32", "int64", "rune", "string",
			"uint", "uint8", "uint16", "uint32", "uint64", "uintptr",
			"len", "cap", "new", "make", "min", "max", "complex", "real", "imag":
			return true
		}
	}
	return false
}

// use changes one place that mentions the function.
func (s *signatureChange) use(loc protocol.Location) error {
	f, err := s.c.file(loc.URI)
	if err != nil {
		return err
	}
	cur, id, ok := f.identAt(loc.Range)
	if !ok {
		return fmt.Errorf("%s:%d uses `%s` in a way that can't be changed", s.c.show(loc.URI), loc.Range.Start.Line+1, s.d.name.Name)
	}
	fun := cur
	info := f.pkg.TypesInfo()
	shift := 0 // the receiver of T.Method(t, ...)
climb:
	for {
		switch fun.ParentEdgeKind() {
		case edge.SelectorExpr_Sel:
			fun = fun.Parent()
			if sel := info.Selections[fun.Node().(*ast.SelectorExpr)]; sel != nil && sel.Kind() == types.MethodExpr {
				shift = 1
			}
		case edge.ParenExpr_X, edge.IndexExpr_X, edge.IndexListExpr_X:
			fun = fun.Parent()
		default:
			break climb
		}
	}
	if fun.ParentEdgeKind() != edge.CallExpr_Fun {
		if s.keepParams && s.keepResults && s.sameTypes() {
			return nil
		}
		return fmt.Errorf("%s uses `%s` as a value, not in a call; change that place first", s.c.at(f, id.Pos()), id.Name)
	}
	curCall := fun.Parent()
	call := curCall.Node().(*ast.CallExpr)
	if !s.keepParams {
		if err := s.arguments(f, curCall, call, shift); err != nil {
			return err
		}
	}
	if !s.keepResults {
		return s.received(f, curCall, call)
	}
	return nil
}

func (s *signatureChange) sameTypes() bool {
	eq := func(new, old []slot) bool {
		for _, n := range new {
			if n.old < 0 || n.text != old[n.old].text {
				return false
			}
		}
		return true
	}
	return eq(s.params, s.oldParams) && eq(s.results, s.oldResults)
}

func (s *signatureChange) arguments(f *changeFile, curCall inspector.Cursor, call *ast.CallExpr, shift int) error {
	if len(call.Args) < shift {
		return fmt.Errorf("%s has too few arguments", s.c.at(f, call.Pos()))
	}
	args := call.Args[shift:]
	last := len(s.oldParams) - 1
	variadic := s.d.obj.Signature().Variadic()
	if n := len(args); n != len(s.oldParams) && (!variadic || n < last) || n == 1 && last > 0 && is[*types.Tuple](f.pkg.TypesInfo().TypeOf(args[0])) {
		if n == 1 {
			return fmt.Errorf("%s passes the results of another call directly; assign them to variables first", s.c.at(f, call.Pos()))
		}
		return fmt.Errorf("%s does not fit the current signature; fix it first", s.c.at(f, call.Pos()))
	}
	// Which arguments each old parameter gets.
	given := func(i int) []ast.Expr {
		if variadic && i == last {
			return args[i:]
		}
		return args[i : i+1]
	}
	kept := make(map[int]bool)
	for _, p := range s.params {
		kept[p.old] = true
	}
	for i := range s.oldParams {
		if kept[i] {
			continue
		}
		for _, a := range given(i) {
			if hasEffects(f.pkg.TypesInfo(), a) {
				return fmt.Errorf("%s would lose the call in `%s`; move it to a statement first", s.c.at(f, a.Pos()), f.source(a.Pos(), a.End()))
			}
			if v := onlyUse(f.pkg.TypesInfo(), a); v != nil {
				return fmt.Errorf("%s passes `%s`, which is used nowhere else; remove that variable first", s.c.at(f, a.Pos()), v.Name())
			}
		}
	}
	values := make([]string, len(s.params))
	for i, p := range s.params {
		if p.old < 0 && p.value != "" {
			v, err := s.written(p.value).in(f, call.Pos(), nil)
			if err != nil {
				return err
			}
			values[i] = v
		}
	}
	// Go evaluates call arguments left to right: swapping arguments or inserting a call before
	// existing arguments can change observable order of side effects.
	type placed struct {
		oldPos int      // -1 for an added parameter
		expr   ast.Expr // non-nil when oldPos >= 0
		text   string   // set when oldPos < 0
		effect int
	}
	info := f.pkg.TypesInfo()
	var order []placed
	for i, p := range s.params {
		switch {
		case p.old >= 0:
			for _, a := range given(p.old) {
				pos := slices.Index(args, a)
				order = append(order, placed{oldPos: pos, expr: a, effect: argEffect(info, f, curCall, a)})
			}
		case values[i] != "":
			eff := 0
			if valueHasCall(values[i]) {
				eff = 2
			}
			order = append(order, placed{oldPos: -1, text: values[i], effect: eff})
		}
	}
	for i, a := range order {
		for _, b := range order[i+1:] {
			if a.oldPos >= 0 && b.oldPos >= 0 && b.oldPos < a.oldPos && a.effect+b.effect >= 3 {
				return fmt.Errorf("%s computes `%s` and `%s` in another order, which can change what the program does; put the first one into a variable before the call",
					s.c.at(f, call.Pos()), f.source(b.expr.Pos(), b.expr.End()), f.source(a.expr.Pos(), a.expr.End()))
			}
			if a.oldPos < 0 && a.effect >= 2 && b.oldPos >= 0 && a.effect+b.effect >= 3 {
				return fmt.Errorf("%s would call `%s` before `%s`, which can change what the program does; put `%s` into a variable before the call",
					s.c.at(f, call.Pos()), a.text, f.source(b.expr.Pos(), b.expr.End()), f.source(b.expr.Pos(), b.expr.End()))
			}
		}
	}
	tall := len(call.Args) > 0 && f.line(call.Args[0].Pos()) > f.line(call.Lparen)
	f.rewrites = append(f.rewrites, rewrite{call.Lparen, call.Rparen + 1, func() string {
		var out []string
		for _, a := range call.Args[:shift] {
			out = append(out, f.text(a.Pos(), a.End()))
		}
		for i, p := range s.params {
			switch {
			case p.old >= 0:
				for _, a := range given(p.old) {
					t := f.text(a.Pos(), a.End())
					if call.Ellipsis.IsValid() && a == args[len(args)-1] {
						t += "..."
					}
					out = append(out, t)
				}
			case values[i] != "":
				out = append(out, values[i])
			}
		}
		if tall && len(out) > 0 {
			return "(\n" + strings.Join(out, ",\n") + ",\n)"
		}
		return "(" + strings.Join(out, ", ") + ")"
	}})
	return nil
}

// onlyUse returns the local variable that e names if nothing else uses it: Go would reject the
// program without this use.
func onlyUse(info *types.Info, e ast.Expr) *types.Var {
	id, ok := ast.Unparen(e).(*ast.Ident)
	if !ok {
		return nil
	}
	v, ok := info.Uses[id].(*types.Var)
	if !ok || v.Kind() != types.LocalVar {
		return nil
	}
	for use, o := range info.Uses {
		if o == v && use != id {
			return nil
		}
	}
	return v
}

// received changes what is done with the results of a call.
func (s *signatureChange) received(f *changeFile, cur inspector.Cursor, call *ast.CallExpr) error {
	for cur.ParentEdgeKind() == edge.ParenExpr_X {
		cur = cur.Parent()
	}
	refuse := func() error { return s.lift(f, cur, call) }
	// Each expression on the left stands for one old result.
	var left []ast.Expr
	var tok *token.Token
	switch p := cur.Parent().Node().(type) {
	case *ast.ReturnStmt:
		if len(p.Results) == 1 && s.inFamily(f, cur) {
			s.passed[call] = true
			return nil
		}
	case *ast.ExprStmt, *ast.GoStmt, *ast.DeferStmt:
		return nil
	case *ast.AssignStmt:
		if len(p.Rhs) != 1 || len(p.Lhs) != len(s.oldResults) || p.Tok != token.ASSIGN && p.Tok != token.DEFINE {
			return refuse()
		}
		left, tok = p.Lhs, &p.Tok
		defer func() {}()
		out, declares, err := s.left(f, left)
		if err != nil {
			return err
		}
		switch {
		case len(s.results) == 0:
			f.replace(p.Pos(), call.Pos(), "")
			return nil
		case *tok == token.DEFINE && !declares:
			f.replace(p.Pos(), p.TokPos+token.Pos(len(p.Tok.String())), out+" =")
		default:
			f.replace(p.Pos(), p.TokPos, out+" ")
		}
		return nil
	case *ast.ValueSpec:
		if len(p.Values) != 1 || len(p.Names) != len(s.oldResults) || p.Type != nil || len(s.results) == 0 {
			return refuse()
		}
		for _, n := range p.Names {
			left = append(left, n)
		}
		out, _, err := s.left(f, left)
		if err != nil {
			return err
		}
		f.replace(p.Names[0].Pos(), p.Names[len(p.Names)-1].End(), out)
		return nil
	}
	return refuse()
}

func (s *signatureChange) left(f *changeFile, left []ast.Expr) (text string, declares bool, err error) {
	info := f.pkg.TypesInfo()
	kept := make(map[int]bool)
	var out []string
	for _, r := range s.results {
		if r.old < 0 {
			out = append(out, "_")
			continue
		}
		kept[r.old] = true
		e := left[r.old]
		out = append(out, f.source(e.Pos(), e.End()))
		if id, ok := e.(*ast.Ident); ok && id.Name != "_" && info.Defs[id] != nil {
			declares = true
		}
	}
	for i, e := range left {
		if id, ok := e.(*ast.Ident); !kept[i] && (!ok || id.Name != "_") {
			return "", false, fmt.Errorf("%s still takes the result that goes away, in `%s`", s.c.at(f, e.Pos()), f.source(e.Pos(), e.End()))
		}
	}
	return strings.Join(out, ", "), declares, nil
}

// inFamily reports whether a place belongs to one of the functions that change, not to a function
// literal in it.
func (s *signatureChange) inFamily(f *changeFile, cur inspector.Cursor) bool {
	for c := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		d, ok := c.Node().(*ast.FuncDecl)
		return ok && slices.ContainsFunc(s.ds, func(o *funcDecl) bool { return o.f == f && o.name == d.Name })
	}
	return false
}

// A lift is a call inside an expression that gets a statement of its own, before the one it is in.
type lift struct {
	f     *changeFile
	call  *ast.CallExpr
	outer inspector.Cursor // the call with the parentheses around it
	stmt  inspector.Cursor
	names []string // variables for the old results
}

// lift plans to put the results of a call into variables, if it runs exactly once with its statement.
func (s *signatureChange) lift(f *changeFile, cur inspector.Cursor, call *ast.CallExpr) error {
	refuse := func(why string) error {
		return fmt.Errorf("%s uses the result of `%s` inside an expression, which can't change along %s; assign it to variables first", s.c.at(f, call.Pos()), s.d.name.Name, why)
	}
	for i := range s.oldResults {
		if !slices.ContainsFunc(s.results, func(n slot) bool { return n.old == i }) {
			return refuse("without that result")
		}
	}
	at := cur
	for {
		parent := at.Parent()
		switch at.ParentEdgeKind() {
		case edge.BinaryExpr_Y:
			if op := parent.Node().(*ast.BinaryExpr).Op; op == token.LAND || op == token.LOR {
				return refuse("because it is not always called")
			}
		case edge.ForStmt_Cond, edge.ForStmt_Post:
			return refuse("because a loop calls it again and again")
		case edge.IfStmt_Cond:
			if parent.Node().(*ast.IfStmt).Init != nil {
				return refuse("because the statement before the condition comes first")
			}
		case edge.SwitchStmt_Tag:
			if parent.Node().(*ast.SwitchStmt).Init != nil {
				return refuse("because the statement before the value comes first")
			}
		case edge.TypeSwitchStmt_Assign:
			if parent.Node().(*ast.TypeSwitchStmt).Init != nil {
				return refuse("because the statement before the value comes first")
			}
		case edge.IfStmt_Else, edge.CaseClause_List, edge.CommClause_Comm:
			return refuse("because it is not always called")
		case edge.LabeledStmt_Stmt:
			return refuse("because of the label before it")
		}
		if _, ok := at.Node().(ast.Stmt); ok && inList(at) {
			break
		}
		if _, ok := parent.Node().(*ast.File); ok {
			return refuse("outside of functions")
		}
		at = parent
	}
	s.lifts = append(s.lifts, &lift{f: f, call: call, outer: cur, stmt: at})
	return nil
}

// liftAll writes the planned statements. Calls of one statement stay in their order.
func (s *signatureChange) liftAll() error {
	for len(s.lifts) > 0 {
		f, stmt := s.lifts[0].f, s.lifts[0].stmt
		var here, rest []*lift
		for _, l := range s.lifts {
			if l.f == f && l.stmt == stmt {
				here = append(here, l)
			} else {
				rest = append(rest, l)
			}
		}
		s.lifts = rest
		// A call runs after those in its arguments and those before it.
		slices.SortFunc(here, func(a, b *lift) int { return int(a.call.End() - b.call.End()) })
		last := here[len(here)-1].call
		info := f.pkg.TypesInfo()
		for c := range stmt.Preorder((*ast.CallExpr)(nil), (*ast.UnaryExpr)(nil)) {
			n := c.Node()
			if n.End() > last.End() || last.Pos() <= n.Pos() || slices.ContainsFunc(here, func(l *lift) bool { return l.call.Pos() <= n.Pos() && n.End() <= l.call.End() }) {
				continue
			}
			literal := false
			for l := range c.Enclosing((*ast.FuncLit)(nil)) {
				literal = literal || l.Node().Pos() >= stmt.Node().Pos()
			}
			if !literal && hasEffects(info, n.(ast.Expr)) {
				return fmt.Errorf("%s calls `%s` after `%s`, an order that would change; assign the result to a variable first", s.c.at(f, last.Pos()), s.d.name.Name, f.source(n.Pos(), n.End()))
			}
		}
		for _, l := range here {
			for _, o := range s.oldResults {
				l.names = append(l.names, s.fresh(f, stmt, o))
			}
		}
		write := func(l *lift) string {
			var left []string
			for _, r := range s.results {
				if r.old < 0 {
					left = append(left, "_")
				} else {
					left = append(left, l.names[r.old])
				}
			}
			return strings.Join(left, ", ") + " := " + f.text(l.call.Pos(), l.call.End())
		}
		at, end := stmt.Node().Pos(), "\n"
		// if v, ok := f(); v > 0 {
		if len(here) == 1 {
			switch n := stmt.Node().(type) {
			case *ast.IfStmt:
				if n.Init == nil {
					at, end = n.Cond.Pos(), "; "
				}
			case *ast.SwitchStmt:
				if n.Init == nil && n.Tag != nil {
					at, end = n.Tag.Pos(), "; "
				}
			}
		}
		f.rewrites = append(f.rewrites, rewrite{at, at, func() string {
			var out strings.Builder
			for _, l := range here {
				out.WriteString(write(l) + end)
			}
			return out.String()
		}})
		for _, l := range here {
			n := l.outer.Node()
			if n == l.call {
				// The text of the call itself is still needed, with what changes in it.
				f.rewrites = append(f.rewrites, rewrite{n.Pos(), n.End(), func() string { return strings.Join(l.names, ", ") }})
			} else {
				f.replace(n.Pos(), n.End(), strings.Join(l.names, ", "))
			}
		}
	}
	return nil
}

// fresh returns a name for a result that nothing around a statement uses.
func (s *signatureChange) fresh(f *changeFile, stmt inspector.Cursor, result slot) string {
	top := enclosingDecl(stmt)
	if s.taken == nil {
		s.taken = make(map[ast.Node]map[string]bool)
	}
	taken := s.taken[top]
	if taken == nil {
		taken = make(map[string]bool)
		ast.Inspect(top, func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok {
				taken[id.Name] = true
			}
			return true
		})
		s.taken[top] = taken
	}
	base := result.name
	if result.blank() {
		base = "result"
		if result.text == "error" {
			base = "err"
		}
	}
	name := base
	for i := 2; taken[name] || f.pkg.Types().Scope().Lookup(name) != nil || types.Universe.Lookup(name) != nil; i++ {
		name = base + strconv.Itoa(i)
	}
	taken[name] = true
	return name
}
