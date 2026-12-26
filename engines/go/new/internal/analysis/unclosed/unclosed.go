// Part of semadex, not of gopls. See engines/go/README.md.

// Package unclosed finds files, connections, responses and the like that a function opens and
// doesn't close on every path.
//
// What opens is known for the standard library and found out for everything else: a function that
// returns what it opened opens too. Values that are stored, or passed to something that may close
// them, are not followed any further, so what is reported is rarely wrong, but not everything is found.
package unclosed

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
	Name: "unclosed",
	Doc: `report files, connections and responses that are not closed

A file from os.Open, a response from http.Get, rows from db.Query and the like must be closed on
every path, also on those that return early because of an error. Functions that return what they
opened count as well.`,
	Run:       run,
	Requires:  []*analysis.Analyzer{inspect.Analyzer, ctrlflow.Analyzer},
	FactTypes: []analysis.Fact{(*role)(nil)},
}

// role is what is known about a function.
type role struct {
	Opens   []int // results that the caller has to close
	Borrows []int // parameters that could be closed and are not, nor kept
}

func (*role) AFact()           {}
func (r *role) String() string { return fmt.Sprintf("opens%v borrows%v", r.Opens, r.Borrows) }

// opens names what opens in the standard library.
var opens = map[string]bool{
	"os.Open": true, "os.Create": true, "os.OpenFile": true, "os.CreateTemp": true, "os.OpenRoot": true,
	"os.OpenInRoot": true, "os.Pipe": true,
	"(*os.Root).Open": true, "(*os.Root).Create": true, "(*os.Root).OpenFile": true, "(*os.Root).OpenRoot": true,
	"io/ioutil.TempFile": true, "(io/fs.FS).Open": true, "(embed.FS).Open": true, "archive/zip.OpenReader": true,
	"(*archive/zip.File).Open": true,
	"net.Dial":                 true, "net.DialTimeout": true, "net.DialTCP": true, "net.DialUDP": true, "net.DialUnix": true,
	"net.DialIP": true, "net.Listen": true, "net.ListenTCP": true, "net.ListenUDP": true, "net.ListenUnix": true,
	"net.ListenPacket": true, "net.ListenIP": true, "(*net.Dialer).Dial": true, "(*net.Dialer).DialContext": true,
	"(*net.ListenConfig).Listen": true, "(*net.ListenConfig).ListenPacket": true, "(net.Listener).Accept": true,
	"(*net.TCPListener).Accept": true, "(*net.TCPListener).AcceptTCP": true, "(*net.UnixListener).Accept": true,
	"crypto/tls.Dial": true, "crypto/tls.DialWithDialer": true, "crypto/tls.Listen": true,
	"net/http.Get": true, "net/http.Post": true, "net/http.PostForm": true,
	"(*net/http.Client).Get": true, "(*net/http.Client).Post": true,
	"(*net/http.Client).PostForm": true, "(*net/http.Client).Do": true,
	"database/sql.Open": true, "(*database/sql.DB).Conn": true,
	"(*database/sql.DB).Query": true, "(*database/sql.DB).QueryContext": true,
	"(*database/sql.Tx).Query": true, "(*database/sql.Tx).QueryContext": true,
	"(*database/sql.Conn).QueryContext": true,
	"(*database/sql.Stmt).Query":        true, "(*database/sql.Stmt).QueryContext": true,
	"(*database/sql.DB).Prepare": true, "(*database/sql.DB).PrepareContext": true,
}

// writers lose what was written if they are never closed. Leaving them open after an error is fine.
var writers = map[string]bool{
	"compress/gzip.NewWriter": true, "compress/gzip.NewWriterLevel": true,
	"compress/zlib.NewWriter": true, "compress/zlib.NewWriterLevel": true, "compress/zlib.NewWriterLevelDict": true,
	"compress/flate.NewWriter": true, "compress/flate.NewWriterDict": true, "compress/lzw.NewWriter": true,
	"archive/zip.NewWriter": true, "archive/tar.NewWriter": true,
	"encoding/base64.NewEncoder": true, "encoding/base32.NewEncoder": true,
}

type checker struct {
	*analysis.Pass
	roles map[*types.Func]*role
}

func run(pass *analysis.Pass) (any, error) {
	c := &checker{pass, make(map[*types.Func]*role)}
	in := pass.ResultOf[inspect.Analyzer].(*inspector.Inspector)

	var decls []*ast.FuncDecl
	for n := range in.PreorderSeq((*ast.FuncDecl)(nil)) {
		if d := n.(*ast.FuncDecl); d.Body != nil {
			decls = append(decls, d)
		}
	}
	// Functions that open through each other.
	for range 5 {
		changed := false
		for _, d := range decls {
			fn, ok := pass.TypesInfo.Defs[d.Name].(*types.Func)
			if !ok {
				continue
			}
			r := c.roleOf(fn, d)
			if old := c.roles[fn]; old == nil || !slices.Equal(old.Opens, r.Opens) || !slices.Equal(old.Borrows, r.Borrows) {
				changed = true
				c.roles[fn] = r
			}
		}
		if !changed {
			break
		}
	}
	for fn, r := range c.roles {
		if r != nil && fn.Pkg() == pass.Pkg && len(r.Opens)+len(r.Borrows) > 0 {
			pass.ExportObjectFact(fn, r)
		}
	}

	cfgs := pass.ResultOf[ctrlflow.Analyzer].(*ctrlflow.CFGs)
	for n := range in.PreorderSeq((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		switch n := n.(type) {
		case *ast.FuncDecl:
			// The end of the program closes everything.
			if n.Body != nil && !(n.Recv == nil && n.Name.Name == "main" && pass.Pkg.Name() == "main") {
				c.check(n.Type, n.Body, cfgs.FuncDecl(n))
			}
		case *ast.FuncLit:
			c.check(n.Type, n.Body, cfgs.FuncLit(n))
		}
	}
	return nil, nil
}

// A resource is a variable that got something open.
type resource struct {
	v      *types.Var
	err    *types.Var // of the same assignment, or a bool that tells if there is something
	node   ast.Node   // the assignment
	call   *ast.CallExpr
	writer bool
}

// resources returns what the body opens and keeps in variables of its own, without functions in it.
func (c *checker) resources(body *ast.BlockStmt, discarded func(*ast.CallExpr)) []resource {
	var out []resource
	add := func(node ast.Node, lhs []ast.Expr, rhs []ast.Expr) {
		if len(rhs) != 1 {
			for i, e := range rhs {
				if call, ok := ast.Unparen(e).(*ast.CallExpr); ok && i < len(lhs) {
					if at, writer := c.opened(call); slices.Contains(at, 0) {
						if v := c.local(lhs[i], body); v != nil {
							out = append(out, resource{v, nil, node, call, writer})
						}
					}
				}
			}
			return
		}
		call, ok := ast.Unparen(rhs[0]).(*ast.CallExpr)
		if !ok {
			return
		}
		at, writer := c.opened(call)
		var err *types.Var
		if len(at) > 0 {
			if id, ok := lhs[len(lhs)-1].(*ast.Ident); ok && len(lhs) > 1 {
				if v := c.variable(id); v != nil && (types.Identical(v.Type(), types.Universe.Lookup("error").Type()) || isBool(v.Type())) {
					err = v
				}
			}
		}
		for _, i := range at {
			if i >= len(lhs) {
				continue
			}
			if id, ok := lhs[i].(*ast.Ident); ok && id.Name == "_" {
				if discarded != nil {
					discarded(call)
				}
			} else if v := c.local(lhs[i], body); v != nil {
				out = append(out, resource{v, err, node, call, writer})
			}
		}
	}
	ast.Inspect(body, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.AssignStmt:
			add(n, n.Lhs, n.Rhs)
		case *ast.ValueSpec:
			lhs := make([]ast.Expr, len(n.Names))
			for i, id := range n.Names {
				lhs[i] = id
			}
			add(n, lhs, n.Values)
		case *ast.ExprStmt:
			if call, ok := ast.Unparen(n.X).(*ast.CallExpr); ok && discarded != nil {
				if at, _ := c.opened(call); len(at) > 0 {
					discarded(call)
				}
			}
		}
		return true
	})
	return out
}

func (c *checker) variable(e ast.Expr) *types.Var {
	id, ok := ast.Unparen(e).(*ast.Ident)
	if !ok {
		return nil
	}
	v, _ := c.TypesInfo.ObjectOf(id).(*types.Var)
	return v
}

// local returns the variable if it belongs to the body.
func (c *checker) local(e ast.Expr, body *ast.BlockStmt) *types.Var {
	if v := c.variable(e); v != nil && body.Pos() <= v.Pos() && v.Pos() < body.End() {
		return v
	}
	return nil
}

// opened returns which results of the call have to be closed.
func (c *checker) opened(call *ast.CallExpr) (at []int, writer bool) {
	fn := typeutil.Callee(c.TypesInfo, call)
	f, ok := fn.(*types.Func)
	if !ok {
		return nil, false
	}
	f = f.Origin()
	results := f.Signature().Results()
	name := f.FullName()
	switch {
	case writers[name]:
		return []int{0}, true
	case opens[name] || opensByName(f):
		for i := range results.Len() {
			if closable(results.At(i).Type()) {
				at = append(at, i)
			}
		}
		return at, false
	}
	if r := c.role(f); r != nil {
		return r.Opens, false
	}
	return nil, false
}

// opensByName reports whether a method of an interface opens, as those of file systems do.
func opensByName(f *types.Func) bool {
	recv := f.Signature().Recv()
	if recv == nil || !types.IsInterface(recv.Type()) {
		return false
	}
	results := f.Signature().Results()
	switch f.Name() {
	case "Open", "OpenFile", "Create":
		return results.Len() == 2 && closable(results.At(0).Type()) && types.Identical(results.At(1).Type(), types.Universe.Lookup("error").Type())
	}
	return false
}

func (c *checker) role(f *types.Func) *role {
	if r, ok := c.roles[f]; ok {
		return r
	}
	if f.Pkg() == c.Pkg {
		return nil
	}
	r := new(role)
	if !c.ImportObjectFact(f, r) {
		r = nil
	}
	c.roles[f] = r
	return r
}

func isResponse(t types.Type) bool {
	if p, ok := types.Unalias(t).(*types.Pointer); ok {
		if n, ok := types.Unalias(p.Elem()).(*types.Named); ok {
			o := n.Obj()
			return o.Name() == "Response" && o.Pkg() != nil && o.Pkg().Path() == "net/http"
		}
	}
	return false
}

// closable reports whether the value has a method Close, or is a response, which has a body with one.
func closable(t types.Type) bool {
	if isResponse(t) {
		return true
	}
	o, _, _ := types.LookupFieldOrMethod(t, false, nil, "Close")
	f, ok := o.(*types.Func)
	return ok && f.Signature().Params().Len() == 0
}

// roleOf finds out what the function does with what it opens and gets.
func (c *checker) roleOf(fn *types.Func, d *ast.FuncDecl) *role {
	r := new(role)
	sig := fn.Signature()
	for i := range sig.Params().Len() {
		p := sig.Params().At(i)
		if p.Name() != "" && p.Name() != "_" && closable(p.Type()) && !(sig.Variadic() && i == sig.Params().Len()-1) {
			if c.uses(d.Body, p) == 0 {
				r.Borrows = append(r.Borrows, i)
			}
		}
	}
	found := make(map[int]bool)
	vars := make(map[*types.Var]bool)
	for _, res := range c.resources(d.Body, nil) {
		// Kept somewhere as well, the caller need not be the one to close it.
		if !res.writer && c.uses(d.Body, res.v)&kept == 0 {
			vars[res.v] = true
		}
	}
	results := sig.Results()
	ast.Inspect(d.Body, func(n ast.Node) bool {
		switch n := n.(type) {
		case *ast.FuncLit:
			return false
		case *ast.ReturnStmt:
			if call, ok := single(n.Results).(*ast.CallExpr); ok {
				at, writer := c.opened(call)
				for _, i := range at {
					if !writer && i < results.Len() && closable(results.At(i).Type()) {
						found[i] = true
					}
				}
			}
			for i, e := range n.Results {
				if v := c.variable(e); v != nil && vars[v] && i < results.Len() && closable(results.At(i).Type()) {
					found[i] = true
				}
			}
		}
		return true
	})
	for i := range results.Len() {
		if found[i] {
			r.Opens = append(r.Opens, i)
		}
	}
	return r
}

func single(list []ast.Expr) ast.Expr {
	if len(list) == 1 {
		return ast.Unparen(list[0])
	}
	return nil
}

// What a use does with a resource, beyond reading from it or writing to it.
type use int

const (
	closed use = 1 << iota
	kept       // stored, or given to something that may close it
	returned
)

// uses returns all that is done with the variable, and with what was built on it.
func (c *checker) uses(root ast.Node, v *types.Var) use {
	return c.usesIn(root, v, c.built(root, v))
}

// built returns the variables with something that reads from or writes to the resource, such as the
// scanner in s := bufio.NewScanner(f).
func (c *checker) built(root ast.Node, v *types.Var) map[*types.Var]bool {
	out := map[*types.Var]bool{}
	for {
		n := len(out)
		c.usesOf(root, v, out, func(id *types.Var) { out[id] = true })
		if len(out) == n {
			return out
		}
	}
}

func (c *checker) usesIn(n ast.Node, v *types.Var, built map[*types.Var]bool) use {
	return c.usesOf(n, v, built, nil)
}

func (c *checker) usesOf(root ast.Node, v *types.Var, built map[*types.Var]bool, build func(*types.Var)) use {
	var out use
	ast.PreorderStack(root, nil, func(n ast.Node, stack []ast.Node) bool {
		id, ok := n.(*ast.Ident)
		if !ok {
			return true
		}
		o, ok := c.TypesInfo.Uses[id].(*types.Var)
		if !ok || o != v && !built[o] {
			return true
		}
		out |= c.use(id, stack, o == v, build)
		return true
	})
	return out
}

// use says what happens to the expression, whose parents are in the stack.
func (c *checker) use(e ast.Expr, stack []ast.Node, itself bool, build func(*types.Var)) use {
	for _, n := range stack {
		if _, ok := n.(*ast.FuncLit); ok {
			return kept // it may run at any time
		}
	}
	for i := len(stack) - 1; i >= 0; i-- {
		parent := func(k int) ast.Node {
			if i-k >= 0 {
				return stack[i-k]
			}
			return nil
		}
		switch p := stack[i].(type) {
		case *ast.ParenExpr:
			e = p
			continue
		case *ast.BinaryExpr, *ast.ExprStmt, *ast.IfStmt, *ast.ForStmt, *ast.BlockStmt:
			return 0
		case *ast.ReturnStmt:
			return returned
		case *ast.SelectorExpr:
			sel := c.TypesInfo.Selections[p]
			if sel == nil {
				return kept
			}
			if sel.Kind() == types.FieldVal {
				if t := c.TypesInfo.TypeOf(e); itself && isResponse(t) && p.Sel.Name == "Body" {
					e = p
					continue
				}
				if itself && closable(sel.Type()) {
					return kept // such as the connection in a client
				}
				return 0
			}
			call, ok := parent(1).(*ast.CallExpr)
			if !ok || call.Fun != p {
				return kept // a method as a value, as in t.Cleanup(f.Close)
			}
			if strings.HasPrefix(p.Sel.Name, "Close") || p.Sel.Name == "Shutdown" {
				if itself || !onlyWraps(c.TypesInfo.TypeOf(e)) {
					return closed
				}
			}
			return 0
		case *ast.CallExpr:
			at := slices.Index(p.Args, e)
			if at < 0 {
				return kept
			}
			switch parent(1).(type) {
			case *ast.GoStmt:
				return kept
			}
			if !c.borrows(p, at) {
				return kept
			}
			if !holds(c.TypesInfo.TypeOf(p)) {
				return 0
			}
			e = p // what the call returns may hold it
			continue
		case *ast.AssignStmt:
			if slices.Contains(p.Lhs, e) {
				return 0
			}
			return c.assigned(p.Lhs, p.Rhs, e, build)
		case *ast.ValueSpec:
			lhs := make([]ast.Expr, len(p.Names))
			for i, id := range p.Names {
				lhs[i] = id
			}
			return c.assigned(lhs, p.Values, e, build)
		default:
			return kept
		}
	}
	return 0
}

// assigned follows a value built on a resource into its variable.
func (c *checker) assigned(lhs, rhs []ast.Expr, e ast.Expr, build func(*types.Var)) use {
	if len(rhs) != 1 {
		at := slices.Index(rhs, e)
		if at < 0 || at >= len(lhs) {
			return kept
		}
		lhs = lhs[at : at+1]
	}
	_, call := e.(*ast.CallExpr)
	for _, l := range lhs {
		if id, ok := l.(*ast.Ident); ok && id.Name == "_" {
			continue
		}
		if !holds(c.TypesInfo.TypeOf(l)) {
			continue
		}
		v := c.variable(l)
		if !call || v == nil || v.Parent() == c.Pkg.Scope() {
			return kept
		}
		if build != nil {
			build(v)
		}
	}
	return 0
}

// holds reports whether a value of the type may hold a resource.
func holds(t types.Type) bool {
	if t == nil {
		return false
	}
	switch u := t.(type) {
	case *types.Tuple:
		for i := range u.Len() {
			if holds(u.At(i).Type()) {
				return true
			}
		}
		return false
	}
	if types.Identical(t, types.Universe.Lookup("error").Type()) {
		return false
	}
	switch u := t.Underlying().(type) {
	case *types.Basic:
		return false
	case *types.Slice:
		return holds(u.Elem())
	case *types.Map:
		return holds(u.Elem())
	}
	return true
}

// onlyWraps reports whether closing a value of the type leaves what it was built on open.
func onlyWraps(t types.Type) bool {
	if p, ok := types.Unalias(t).(*types.Pointer); ok {
		t = p.Elem()
	}
	n, ok := types.Unalias(t).(*types.Named)
	if !ok || n.Obj().Pkg() == nil {
		return false
	}
	path := n.Obj().Pkg().Path()
	return path == "io" || strings.HasPrefix(path, "compress/") || strings.HasPrefix(path, "archive/") || strings.HasPrefix(path, "encoding/")
}

// borrows reports whether the call leaves it to the caller to close its argument.
func (c *checker) borrows(call *ast.CallExpr, at int) bool {
	f, ok := typeutil.Callee(c.TypesInfo, call).(*types.Func)
	if !ok || f.Pkg() == nil {
		return false
	}
	f = f.Origin()
	path := f.Pkg().Path()
	if path == "fmt" || path == "log" {
		return true
	}
	params := f.Signature().Params()
	if params.Len() == 0 {
		return false // this doesn't compile
	}
	if at >= params.Len() {
		at = params.Len() - 1
	}
	t := params.At(at).Type()
	if s, ok := t.(*types.Slice); ok && f.Signature().Variadic() && at == params.Len()-1 {
		t = s.Elem()
	}
	if r := c.role(f); r != nil && slices.Contains(r.Borrows, at) {
		return true
	}
	// A plain reader or writer is not closed. Requests are the exception.
	if i, ok := t.Underlying().(*types.Interface); ok && !isTypeParam(t) && i.NumMethods() > 0 && !closable(t) {
		return path != "net/http"
	}
	return false
}

func isBool(t types.Type) bool { return types.Identical(t.Underlying(), types.Typ[types.Bool]) }

func isTypeParam(t types.Type) bool { _, ok := types.Unalias(t).(*types.TypeParam); return ok }

func (c *checker) check(ftype *ast.FuncType, body *ast.BlockStmt, g *cfg.CFG) {
	if g == nil {
		return
	}
	// Tests seldom care.
	if strings.HasSuffix(c.Fset.Position(body.Pos()).Filename, "_test.go") {
		return
	}
	list := c.resources(body, func(call *ast.CallExpr) {
		c.ReportRangef(call, "what %s returns has to be closed, and is dropped here", types.ExprString(call.Fun))
	})
	for _, r := range list {
		built := c.built(body, r.v)
		all := c.usesIn(body, r.v, built)
		what := r.v.Name()
		if isResponse(r.v.Type()) {
			what += ".Body"
		}
		if r.writer {
			if all == 0 {
				c.ReportRangef(r.call, "%s is never closed, so the end of what was written may be missing", what)
			}
			continue
		}
		ret := c.open(g, r, built)
		if ret == nil {
			continue
		}
		if all&^returned == 0 && all&returned == 0 {
			c.Report(analysis.Diagnostic{
				Pos: r.call.Pos(), End: r.call.End(),
				Message:        fmt.Sprintf("%s is never closed", what),
				SuggestedFixes: c.deferClose(body, r, what),
			})
			continue
		}
		line := c.Fset.Position(ret.Pos()).Line
		end := ret.End()
		if c.Fset.File(ret.Pos()) != c.Fset.File(end) {
			end = ret.Pos()
		}
		c.Report(analysis.Diagnostic{
			Pos: r.call.Pos(), End: r.call.End(),
			Message: fmt.Sprintf("%s is still open when the function returns in line %d", what, line),
			Related: []analysis.RelatedInformation{{Pos: ret.Pos(), End: end, Message: fmt.Sprintf("returns without closing %s", what)}},
		})
	}
}

// deferClose closes the resource after its error was checked.
func (c *checker) deferClose(body *ast.BlockStmt, r resource, what string) []analysis.SuggestedFix {
	var fix []analysis.SuggestedFix
	ast.PreorderStack(body, nil, func(n ast.Node, stack []ast.Node) bool {
		b, ok := n.(*ast.BlockStmt)
		if !ok {
			return true
		}
		i := slices.IndexFunc(b.List, func(s ast.Stmt) bool { return s == r.node })
		if i < 0 {
			return true
		}
		for _, n := range stack {
			switch n.(type) {
			case *ast.ForStmt, *ast.RangeStmt:
				return false // it would only close at the end of the function
			}
		}
		if i+1 < len(b.List) && r.err != nil {
			if s, ok := b.List[i+1].(*ast.IfStmt); ok && s.Init == nil {
				if holds, not := c.closedBranch(s.Cond, r, true); holds || not {
					i++
				}
			}
		}
		at := b.List[i].End()
		indent := strings.Repeat("\t", max(c.Fset.Position(b.List[i].Pos()).Column-1, 0))
		text := "defer " + what + ".Close()"
		fix = []analysis.SuggestedFix{{
			Message:   "Add " + text,
			TextEdits: []analysis.TextEdit{{Pos: at, End: at, NewText: []byte("\n" + indent + text)}},
		}}
		return false
	})
	return fix
}

// open returns a return statement that can be reached with the resource open.
func (c *checker) open(g *cfg.CFG, r resource, built map[*types.Var]bool) *ast.ReturnStmt {
	type state struct {
		b      *cfg.Block
		failed bool // whether err still tells if opening failed
	}
	seen := make(map[state]bool)
	var walk func(b *cfg.Block, nodes []ast.Node, err bool) *ast.ReturnStmt
	walk = func(b *cfg.Block, nodes []ast.Node, err bool) *ast.ReturnStmt {
		for _, n := range nodes {
			if ret, ok := n.(*ast.ReturnStmt); ok {
				if c.usesIn(ret, r.v, built) != 0 {
					return nil
				}
				return ret
			}
			if c.usesIn(n, r.v, built)&(closed|kept) != 0 {
				return nil
			}
			var lhs []ast.Expr
			switch n := n.(type) {
			case *ast.AssignStmt:
				lhs = n.Lhs
			}
			for _, l := range lhs {
				switch v := c.variable(l); {
				case v == nil:
				case v == r.v:
					return nil
				case v == r.err:
					err = false
				}
			}
		}
		var skip [2]bool
		if len(b.Succs) == 2 && len(b.Nodes) > 0 {
			if cond, ok := b.Nodes[len(b.Nodes)-1].(ast.Expr); ok {
				skip[0], skip[1] = c.closedBranch(cond, r, err)
			}
		}
		for i, next := range b.Succs {
			if s := (state{next, err}); !(len(b.Succs) == 2 && skip[i]) && !seen[s] {
				seen[s] = true
				if ret := walk(next, next.Nodes, err); ret != nil {
					return ret
				}
			}
		}
		return nil
	}
	for _, b := range g.Blocks {
		if i := slices.Index(b.Nodes, r.node); i >= 0 && b.Live {
			return walk(b, b.Nodes[i+1:], r.err != nil)
		}
	}
	return nil
}

// closedBranch reports whether nothing can be open if the condition holds, and if it doesn't.
func (c *checker) closedBranch(cond ast.Expr, r resource, err bool) (holds, not bool) {
	isErr := func(e ast.Expr) bool { v := c.variable(e); return err && v != nil && v == r.err }
	isNil := func(e ast.Expr) bool { return c.TypesInfo.Types[e].IsNil() }
	switch e := ast.Unparen(cond).(type) {
	case *ast.Ident: // ok
		return false, isErr(e)
	case *ast.UnaryExpr:
		if e.Op == token.NOT {
			holds, not = c.closedBranch(e.X, r, err)
			return not, holds
		}
	case *ast.BinaryExpr:
		x, y := ast.Unparen(e.X), ast.Unparen(e.Y)
		if isNil(x) {
			x, y = y, x
		}
		switch e.Op {
		case token.LAND, token.LOR:
			xHolds, xNot := c.closedBranch(x, r, err)
			yHolds, yNot := c.closedBranch(y, r, err)
			if e.Op == token.LAND {
				return xHolds || yHolds, xNot && yNot
			}
			return xHolds && yHolds, xNot || yNot
		case token.EQL, token.NEQ:
			switch {
			case isErr(x) && isNil(y):
				not = true
			case isErr(x) || isErr(y): // err == io.EOF
				holds = true
			case c.variable(x) == r.v && isNil(y):
				holds = true
			}
			if e.Op == token.NEQ {
				return not, holds
			}
			return holds, not
		}
	case *ast.CallExpr:
		// os.IsNotExist(err), errors.Is(err, x)
		if slices.ContainsFunc(e.Args, isErr) {
			return true, false
		}
		// Rows close themselves after the last one.
		if s, ok := ast.Unparen(e.Fun).(*ast.SelectorExpr); ok && s.Sel.Name == "Next" && c.variable(s.X) == r.v {
			return false, true
		}
	}
	return false, false
}
