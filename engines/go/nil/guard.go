package main

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
)

// Guards finds findings that the source rules out, for reasons that NilAway can't see: a variable
// that a closure assigns, an implementation of an interface that does nothing, and a nil that comes with another result which the caller looks
// at, as in
//
//	ref, start := parse() // return nil, -1
//	if start > -1 {
//		ref.Use()
//	}
type guards struct {
	fset  *token.FileSet
	files map[string]*ast.File // nil if there is none
}

func newGuards() *guards {
	return &guards{fset: token.NewFileSet(), files: make(map[string]*ast.File)}
}

var (
	unassigned = regexp.MustCompile("^(\\S+?\\.go):(\\d+):(\\d+): unassigned variable `(\\w+)`")
	returned   = regexp.MustCompile("^(\\S+?\\.go):(\\d+):(\\d+): literal `nil` returned from `(\\w+)\\(\\)` in position (\\d+)")
	passedOn   = regexp.MustCompile("^(\\S+?\\.go):(\\d+):(\\d+): result \\d+ of `(\\w+)\\(\\)` returned from `(\\w+)\\(\\)` in position \\d+")
	from       = regexp.MustCompile("^(\\S+?\\.go):(\\d+):(\\d+): result (\\d+) of `(\\w+)\\(\\)` .*? to `(\\w+)` at (\\S+?\\.go):(\\d+)")
)

var (
	// Elements of maps and slices. That a key is missing, or an element nil, is a guess for each of them.
	element  = regexp.MustCompile("^\\S+: (?:index of a map|deep read from|literal `nil` assigned deeply)")
	global   = regexp.MustCompile("^(\\S+?\\.go):\\d+:\\d+: nilable value assigned into global variable `(\\w+)`")
	received = regexp.MustCompile("result \\d+ of .*? to `(\\w+)` at (\\S+?\\.go):(\\d+)")
)

// ruledOut takes the text of a finding with paths that can be opened.
func (g *guards) ruledOut(text string) bool {
	steps := strings.Split(text, "; then ")
	if element.MatchString(steps[0]) {
		return true
	}
	if m := global.FindStringSubmatch(steps[0]); m != nil {
		return token.IsExported(m[2]) || g.setElsewhere(m[1], m[2])
	}
	if m := unassigned.FindStringSubmatch(steps[0]); m != nil {
		return g.assigned(m[1], number(m[2]), m[4])
	}
	if m := received.FindStringSubmatch(steps[0]); m != nil && g.dropsError(m[2], number(m[3])) {
		return true
	}
	m := returned.FindStringSubmatch(steps[0])
	if m == nil {
		return false
	}
	source := m[1]
	path, _ := g.enclosing(source, number(m[2]), number(m[3]))
	if isStub(path) && len(steps) > 1 && strings.Contains(steps[1], "returned as result ") {
		return true
	}
	results := resultsOf(path)
	if len(results) < 2 {
		return false
	}
	for _, step := range steps[1:] {
		if strings.Contains(step, "returned as result ") {
			continue // the same, through an interface
		}
		if m := from.FindStringSubmatch(step); m != nil {
			return g.excluded(m[1], number(m[2]), number(m[3]), m[7], number(m[8]), m[6], number(m[4]), results, source)
		}
		m := passedOn.FindStringSubmatch(step)
		if m == nil {
			return false
		}
		// Only `return f()` hands on the other results.
		path, _ := g.enclosing(m[1], number(m[2]), number(m[3]))
		if r := resultsOf(path); len(r) != 1 {
			return false
		}
	}
	return false
}

func number(s string) int {
	n, _ := strconv.Atoi(s)
	return n
}

func (g *guards) file(path string) *ast.File {
	f, ok := g.files[path]
	if !ok {
		f, _ = parser.ParseFile(g.fset, filepath.FromSlash(path), nil, parser.SkipObjectResolution)
		g.files[path] = f
	}
	return f
}

// enclosing returns the nodes around a place, the outermost first.
func (g *guards) enclosing(path string, line, column int) ([]ast.Node, token.Pos) {
	f := g.file(path)
	if f == nil {
		return nil, token.NoPos
	}
	tok := g.fset.File(f.FileStart)
	if line < 1 || line > tok.LineCount() {
		return nil, token.NoPos
	}
	pos := tok.LineStart(line) + token.Pos(max(column-1, 0))
	var nodes []ast.Node
	ast.Inspect(f, func(n ast.Node) bool {
		if n == nil || pos < n.Pos() || pos >= n.End() {
			return false
		}
		nodes = append(nodes, n)
		return true
	})
	return nodes, pos
}

func resultsOf(path []ast.Node) []ast.Expr {
	for _, n := range slices.Backward(path) {
		if r, ok := n.(*ast.ReturnStmt); ok {
			return r.Results
		}
	}
	return nil
}

// isStub reports whether a function does nothing but return. As an implementation of an interface it
// stands for "nothing here", and callers aren't expected to have it.
func isStub(path []ast.Node) bool {
	for _, n := range path {
		if fd, ok := n.(*ast.FuncDecl); ok {
			return fd.Body != nil && len(fd.Body.List) == 1
		}
	}
	return false
}

// variable names the unassigned variable that a finding starts from, if it does.
func (g *guards) variable(text string) string {
	m := unassigned.FindStringSubmatch(text)
	if m == nil {
		return ""
	}
	path, _ := g.enclosing(m[1], number(m[2]), number(m[3]))
	for _, n := range path {
		if fd, ok := n.(*ast.FuncDecl); ok {
			return m[1] + " " + strconv.Itoa(int(fd.Pos())) + " " + m[4]
		}
	}
	return ""
}

// setElsewhere reports whether a function of the package gives a global variable its value, such as
// one that a program calls when it starts.
func (g *guards) setElsewhere(path, name string) bool {
	files, _ := filepath.Glob(filepath.Join(filepath.Dir(filepath.FromSlash(path)), "*.go"))
	for _, p := range files {
		f := g.file(filepath.ToSlash(p))
		if f == nil || strings.HasSuffix(p, "_test.go") {
			continue
		}
		found := false
		ast.Inspect(f, func(n ast.Node) bool {
			if a, ok := n.(*ast.AssignStmt); ok && a.Tok == token.ASSIGN {
				found = found || slices.ContainsFunc(a.Lhs, func(e ast.Expr) bool { id, ok := e.(*ast.Ident); return ok && id.Name == name })
			}
			return !found
		})
		if found {
			return true
		}
	}
	return false
}

// dropsError reports whether the author says in this line that the call can't fail: `x, _ := f()`.
func (g *guards) dropsError(path string, line int) bool {
	f := g.file(path)
	found := false
	if f != nil {
		ast.Inspect(f, func(n ast.Node) bool {
			if a, ok := n.(*ast.AssignStmt); ok && len(a.Rhs) == 1 && len(a.Lhs) > 1 && g.fset.Position(a.Pos()).Line == line {
				id, ok := a.Lhs[len(a.Lhs)-1].(*ast.Ident)
				found = found || ok && id.Name == "_"
			}
			return !found
		})
	}
	return found
}

// assigned reports whether something gives the variable a value before the line. NilAway saw that,
// but not that it always happens, which mostly follows from how the program works.
func (g *guards) assigned(path string, line int, name string) bool {
	f := g.file(path)
	if f == nil {
		return false
	}
	tok := g.fset.File(f.FileStart)
	for _, d := range f.Decls {
		fd, ok := d.(*ast.FuncDecl)
		if !ok || fd.Body == nil || tok.Line(fd.Pos()) > line || tok.Line(fd.End()) < line {
			continue
		}
		is := func(e ast.Expr) bool {
			id, ok := ast.Unparen(e).(*ast.Ident)
			return ok && id.Name == name
		}
		found := false
		depth := 0
		var visit func(ast.Node) bool
		visit = func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.FuncLit:
				if !slices.ContainsFunc(names(n.Type), func(id *ast.Ident) bool { return id.Name == name }) {
					depth++
					ast.Inspect(n.Body, visit)
					depth--
				}
				return false
			case *ast.AssignStmt:
				found = found || (depth > 0 || tok.Line(n.Pos()) < line) && n.Tok == token.ASSIGN && slices.ContainsFunc(n.Lhs, is)
			case *ast.UnaryExpr:
				found = found || n.Op == token.AND && is(n.X) && tok.Line(n.Pos()) <= line
			}
			return true
		}
		ast.Inspect(fd.Body, visit)
		return found
	}
	return false
}

func names(t *ast.FuncType) []*ast.Ident {
	var out []*ast.Ident
	for _, l := range []*ast.FieldList{t.Params, t.Results} {
		if l != nil {
			for _, f := range l.List {
				out = append(out, f.Names...)
			}
		}
	}
	return out
}

// excluded reports whether the place where a result is used can't be reached with these results.
func (g *guards) excluded(path string, line, column int, assigned string, at int, name string, index int, results []ast.Expr, source string) bool {
	if path != assigned {
		return false
	}
	nodes, pos := g.enclosing(path, line, column)
	known := facts{values: make(map[string]ast.Expr), enums: g.enumerations(source)}
	var after token.Pos
	for _, n := range nodes {
		fd, ok := n.(*ast.FuncDecl)
		if !ok {
			continue
		}
		ast.Inspect(fd, func(n ast.Node) bool {
			a, ok := n.(*ast.AssignStmt)
			if !ok || g.fset.Position(a.Pos()).Line != at || len(a.Lhs) != len(results) || len(a.Rhs) != 1 || index >= len(a.Lhs) {
				return true
			}
			if id, ok := a.Lhs[index].(*ast.Ident); !ok || id.Name != name {
				return true
			}
			after = a.End()
			for i, l := range a.Lhs {
				if id, ok := l.(*ast.Ident); ok && i != index && id.Name != "_" {
					known.values[id.Name] = results[i]
				}
			}
			return true
		})
	}
	if len(known.values) == 0 {
		return false
	}
	// What was assigned again says nothing.
	for _, n := range nodes {
		if fd, ok := n.(*ast.FuncDecl); ok {
			ast.Inspect(fd, func(n ast.Node) bool {
				if a, ok := n.(*ast.AssignStmt); ok && a.Pos() >= after && a.Pos() < pos {
					for _, l := range a.Lhs {
						if id, ok := l.(*ast.Ident); ok {
							delete(known.values, id.Name)
						}
					}
				}
				return true
			})
		}
	}
	for i, n := range nodes {
		var inner ast.Node
		if i+1 < len(nodes) {
			inner = nodes[i+1]
		}
		switch n := n.(type) {
		case *ast.IfStmt:
			if n.Cond.Pos() >= after && (inner == n.Body && truth(n.Cond, known) == no || inner == n.Else && truth(n.Cond, known) == yes) {
				return true
			}
		case *ast.BinaryExpr:
			// x != nil && x.y
			if inner == n.Y && (n.Op == token.LAND && truth(n.X, known) == no || n.Op == token.LOR && truth(n.X, known) == yes) {
				return true
			}
		case *ast.SwitchStmt:
			if n.Pos() >= after && i+2 < len(nodes) {
				if c, ok := nodes[i+2].(*ast.CaseClause); ok && len(c.List) > 0 && !slices.ContainsFunc(c.List, func(e ast.Expr) bool {
					if n.Tag == nil {
						return truth(e, known) != no
					}
					return compare(n.Tag, e, token.EQL, known) != no
				}) && !fallsInto(n, c) {
					return true
				}
			}
		case *ast.BlockStmt:
			if leftBefore(n.List, inner, after, known) {
				return true
			}
		case *ast.CaseClause:
			if leftBefore(n.Body, inner, after, known) {
				return true
			}
		}
	}
	return false
}

func fallsInto(s *ast.SwitchStmt, c *ast.CaseClause) bool {
	i := slices.Index(s.Body.List, ast.Stmt(c))
	if i < 1 {
		return false
	}
	before := s.Body.List[i-1].(*ast.CaseClause).Body
	if len(before) == 0 {
		return false
	}
	b, ok := before[len(before)-1].(*ast.BranchStmt)
	return ok && b.Tok == token.FALLTHROUGH
}

// leftBefore reports whether one of the statements before this one leaves, given what is known.
func leftBefore(list []ast.Stmt, this ast.Node, after token.Pos, known facts) bool {
	for _, s := range list {
		if s == this {
			return false
		}
		if i, ok := s.(*ast.IfStmt); ok && i.Cond.Pos() >= after && truth(i.Cond, known) == yes && leaves(i.Body.List) {
			return true
		}
	}
	return false
}

func leaves(list []ast.Stmt) bool {
	if len(list) == 0 {
		return false
	}
	switch s := list[len(list)-1].(type) {
	case *ast.ReturnStmt:
		return true
	case *ast.BranchStmt:
		return s.Tok != token.FALLTHROUGH
	case *ast.ExprStmt:
		c, ok := s.X.(*ast.CallExpr)
		if !ok {
			return false
		}
		id, ok := c.Fun.(*ast.Ident)
		return ok && id.Name == "panic"
	}
	return false
}

// Facts are the results that a call gave, and constants that surely differ.
type facts struct {
	values map[string]ast.Expr
	enums  map[string]int // number of the group by name
}

// enumerations returns the constants declared with iota in the folder of a file.
func (g *guards) enumerations(path string) map[string]int {
	enums := make(map[string]int)
	files, _ := filepath.Glob(filepath.Join(filepath.Dir(path), "*.go"))
	group := 0
	for _, name := range files {
		f := g.file(filepath.ToSlash(name))
		if f == nil {
			continue
		}
		for _, d := range f.Decls {
			d, ok := d.(*ast.GenDecl)
			if !ok || d.Tok != token.CONST {
				continue
			}
			group++
			counts := false
			for i, s := range d.Specs {
				s := s.(*ast.ValueSpec)
				if len(s.Values) > 0 {
					uses := false
					ast.Inspect(s.Values[0], func(n ast.Node) bool {
						id, ok := n.(*ast.Ident)
						uses = uses || ok && id.Name == "iota"
						return true
					})
					counts = uses && i == 0
				}
				if counts && len(s.Names) == 1 {
					enums[s.Names[0].Name] = group
				}
			}
		}
	}
	return enums
}

func named(e ast.Expr) string {
	switch e := e.(type) {
	case *ast.Ident:
		return e.Name
	case *ast.SelectorExpr:
		return e.Sel.Name
	}
	return ""
}

type answer int

const (
	unknown answer = iota
	yes
	no
)

func (a answer) not() answer {
	switch a {
	case yes:
		return no
	case no:
		return yes
	}
	return unknown
}

func is(b bool) answer {
	if b {
		return yes
	}
	return no
}

// truth evaluates a condition.
func truth(e ast.Expr, known facts) answer {
	switch e := ast.Unparen(e).(type) {
	case *ast.Ident:
		if e.Name == "true" || e.Name == "false" {
			return is(e.Name == "true")
		}
		if v := known.values[e.Name]; v != nil {
			return truth(v, facts{})
		}
	case *ast.UnaryExpr:
		if e.Op == token.NOT {
			return truth(e.X, known).not()
		}
	case *ast.BinaryExpr:
		switch e.Op {
		case token.LAND, token.LOR:
			decides := no
			if e.Op == token.LOR {
				decides = yes
			}
			a, b := truth(e.X, known), truth(e.Y, known)
			if a == decides || b == decides {
				return decides
			}
			if a == unknown || b == unknown {
				return unknown
			}
			return decides.not()
		case token.EQL, token.NEQ, token.LSS, token.LEQ, token.GTR, token.GEQ:
			return compare(e.X, e.Y, e.Op, known)
		}
	}
	return unknown
}

func compare(x, y ast.Expr, op token.Token, known facts) answer {
	value := func(e ast.Expr) (ast.Expr, bool) {
		if id, ok := ast.Unparen(e).(*ast.Ident); ok {
			if v := known.values[id.Name]; v != nil {
				return ast.Unparen(v), true
			}
		}
		return ast.Unparen(e), false
	}
	x, a := value(x)
	y, b := value(y)
	if !a && !b {
		return unknown
	}
	if n, ok := integer(x); ok {
		if m, ok := integer(y); ok {
			switch op {
			case token.EQL:
				return is(n == m)
			case token.NEQ:
				return is(n != m)
			case token.LSS:
				return is(n < m)
			case token.LEQ:
				return is(n <= m)
			case token.GTR:
				return is(n > m)
			default:
				return is(n >= m)
			}
		}
	}
	if op != token.EQL && op != token.NEQ {
		return unknown
	}
	same := unknown
	p, q := constant(x), constant(y)
	v, w := named(x), named(y)
	switch {
	case p != "" && p == q:
		same = yes
	case p != "" && q != "":
		same = no
	case v != "" && known.enums[v] != 0 && known.enums[v] == known.enums[w]:
		same = is(v == w)
	case p == "nil" && isError(y) || q == "nil" && isError(x):
		same = no
	}
	if op == token.NEQ {
		return same.not()
	}
	return same
}

func integer(e ast.Expr) (int, bool) {
	negative := false
	if u, ok := e.(*ast.UnaryExpr); ok && u.Op == token.SUB {
		negative, e = true, u.X
	}
	l, ok := e.(*ast.BasicLit)
	if !ok || l.Kind != token.INT {
		return 0, false
	}
	n, err := strconv.Atoi(l.Value)
	if negative {
		n = -n
	}
	return n, err == nil
}

// constant returns nil, true, false, or a text as it is written.
func constant(e ast.Expr) string {
	switch e := e.(type) {
	case *ast.BasicLit:
		if e.Kind == token.STRING {
			return e.Value
		}
	case *ast.Ident:
		if e.Name == "nil" || e.Name == "true" || e.Name == "false" {
			return e.Name
		}
	}
	return ""
}

// isError tells whether an expression surely makes an error.
func isError(e ast.Expr) bool {
	c, ok := e.(*ast.CallExpr)
	if !ok {
		return false
	}
	s, ok := c.Fun.(*ast.SelectorExpr)
	if !ok {
		return false
	}
	p, ok := s.X.(*ast.Ident)
	return ok && (p.Name == "errors" && s.Sel.Name == "New" || p.Name == "fmt" && s.Sel.Name == "Errorf")
}
