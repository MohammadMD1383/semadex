// Part of semadex, not of gopls. See engines/go/README.md.

// Package sqlargs compares SQL in Go code with the Go values around it.
//
//	db.Query("SELECT name FROM users WHERE id = ? AND age > ?", id) // two placeholders, one value
//	row.Scan(&id, &name)                                            // the query selects one column
//
// Both compile, and fail each time they run. It counts only, so it needs to know neither the
// database nor its tables, and it says nothing about queries that are put together at run time.
package sqlargs

import (
	"go/ast"
	"go/constant"
	"go/token"
	"go/types"
	"strconv"
	"strings"

	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/passes/inspect"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/go/types/typeutil"
)

var Analyzer = &analysis.Analyzer{
	Name: "sqlargs",
	Doc: `report SQL queries that get too few or too many values

A query with two placeholders needs two values, and a row with three columns three variables in Scan.
Otherwise the call compiles and always fails.`,
	Run:      run,
	Requires: []*analysis.Analyzer{inspect.Analyzer},
}

// The packages whose methods take a query and then its values.
var packages = map[string]bool{
	"database/sql": true, "github.com/jmoiron/sqlx": true,
	"github.com/jackc/pgx/v4": true, "github.com/jackc/pgx/v4/pgxpool": true,
	"github.com/jackc/pgx/v5": true, "github.com/jackc/pgx/v5/pgxpool": true,
}

var methods = map[string]bool{
	"Exec": true, "ExecContext": true, "MustExec": true, "MustExecContext": true, "Query": true, "QueryContext": true, "QueryRow": true,
	"QueryRowContext": true, "Queryx": true, "QueryxContext": true, "QueryRowx": true, "QueryRowxContext": true,
	"Get": true, "GetContext": true, "Select": true, "SelectContext": true, "Prepare": true, "PrepareContext": true, "Preparex": true, "PreparexContext": true,
}

type checker struct {
	*analysis.Pass
	once map[*types.Var]ast.Expr // the one value that a local variable ever gets
}

func run(pass *analysis.Pass) (any, error) {
	uses := false
	for _, p := range pass.Pkg.Imports() {
		uses = uses || packages[p.Path()]
	}
	if !uses {
		return nil, nil
	}
	c := &checker{pass, make(map[*types.Var]ast.Expr)}
	in := pass.ResultOf[inspect.Analyzer].(*inspector.Inspector)
	c.assignments(in)
	for n := range in.PreorderSeq((*ast.CallExpr)(nil)) {
		call := n.(*ast.CallExpr)
		if strings.HasSuffix(pass.Fset.File(call.Pos()).Name(), "_test.go") {
			continue // running it tells, and some want the error
		}
		if q, args, ok := c.query(call); ok {
			c.values(call, q, args)
		}
		c.scan(call)
	}
	return nil, nil
}

func (c *checker) assignments(in *inspector.Inspector) {
	set := func(e, value ast.Expr) {
		id, ok := ast.Unparen(e).(*ast.Ident)
		if !ok {
			return
		}
		v, ok := c.TypesInfo.ObjectOf(id).(*types.Var)
		if !ok || v.Kind() != types.LocalVar {
			return
		}
		if _, again := c.once[v]; again {
			value = nil
		}
		c.once[v] = value
	}
	for n := range in.PreorderSeq((*ast.AssignStmt)(nil), (*ast.ValueSpec)(nil), (*ast.UnaryExpr)(nil), (*ast.RangeStmt)(nil)) {
		switch n := n.(type) {
		case *ast.AssignStmt:
			for i, l := range n.Lhs {
				switch {
				case n.Tok != token.ASSIGN && n.Tok != token.DEFINE:
					set(l, nil)
				case len(n.Lhs) == len(n.Rhs):
					set(l, n.Rhs[i])
				case i == 0:
					set(l, n.Rhs[0]) // rows, err := db.Query(..)
				default:
					set(l, nil)
				}
			}
		case *ast.ValueSpec:
			for i, id := range n.Names {
				if len(n.Values) == len(n.Names) {
					set(id, n.Values[i])
				} else {
					set(id, nil)
				}
			}
		case *ast.UnaryExpr:
			if n.Op == token.AND {
				set(n.X, nil)
			}
		case *ast.RangeStmt:
			if n.Key != nil {
				set(n.Key, nil)
			}
			if n.Value != nil {
				set(n.Value, nil)
			}
		}
	}
}

// value follows a variable that is set once to what it is set to.
func (c *checker) value(e ast.Expr) ast.Expr {
	e = ast.Unparen(e)
	if id, ok := e.(*ast.Ident); ok {
		if v, ok := c.TypesInfo.Uses[id].(*types.Var); ok && c.once[v] != nil {
			return ast.Unparen(c.once[v])
		}
	}
	return e
}

func (c *checker) method(call *ast.CallExpr) (*types.Func, bool) {
	fn, ok := typeutil.Callee(c.TypesInfo, call).(*types.Func)
	if !ok || fn.Pkg() == nil || !packages[fn.Pkg().Path()] || fn.Signature().Recv() == nil {
		return nil, false
	}
	return fn, true
}

// query returns the query of a call and the values for it.
func (c *checker) query(call *ast.CallExpr) (*query, []ast.Expr, bool) {
	fn, ok := c.method(call)
	if !ok || !methods[fn.Name()] || call.Ellipsis.IsValid() {
		return nil, nil, false
	}
	params := fn.Signature().Params()
	at := -1
	for i := range min(params.Len(), len(call.Args)) {
		if b, ok := types.Unalias(params.At(i).Type()).(*types.Basic); ok && b.Kind() == types.String {
			at = i // the last one: pgx's Prepare has a name first
		}
	}
	var text ast.Expr
	switch {
	case at >= 0:
		text = call.Args[at]
	case strings.HasPrefix(fn.Name(), "Prepare"):
		return nil, nil, false
	default: // of a statement
		sel, ok := ast.Unparen(call.Fun).(*ast.SelectorExpr)
		if !ok {
			return nil, nil, false
		}
		prepare, ok := c.value(sel.X).(*ast.CallExpr)
		if !ok {
			return nil, nil, false
		}
		if fn, ok := c.method(prepare); !ok || !strings.HasPrefix(fn.Name(), "Prepare") {
			return nil, nil, false
		}
		q, _, ok := c.query(prepare)
		if !ok {
			return nil, nil, false
		}
		first := params.Len()
		if fn.Signature().Variadic() {
			first--
		}
		return q, call.Args[min(first, len(call.Args)):], true
	}
	v := c.TypesInfo.Types[c.value(text)].Value
	if v == nil || v.Kind() != constant.String {
		return nil, nil, false
	}
	q := parse(constant.StringVal(v))
	return q, call.Args[min(at+1, len(call.Args)):], q != nil
}

func (c *checker) values(call *ast.CallExpr, q *query, args []ast.Expr) {
	fn, _ := c.method(call)
	if q.named || strings.HasPrefix(fn.Name(), "Prepare") {
		return
	}
	for _, a := range args {
		t := c.TypesInfo.TypeOf(a)
		if t == nil {
			return
		}
		if p, ok := t.(*types.Pointer); ok {
			t = p.Elem()
		}
		if n, ok := types.Unalias(t).(*types.Named); ok && n.Obj().Pkg() != nil {
			switch p := n.Obj().Pkg().Path(); {
			case p == "database/sql" && n.Obj().Name() == "NamedArg", strings.HasPrefix(p, "github.com/jackc/pgx/"):
				return // options, or values by name
			}
		}
		if is[*types.Tuple](t) {
			return
		}
	}
	if q.marks && strings.HasPrefix(fn.Pkg().Path(), "github.com/jackc/pgx/") {
		return // it only knows $1
	}
	if q.values != len(args) {
		c.ReportRangef(call, "the query has %s and gets %s, so this always fails", count(q.values, "placeholder"), count(len(args), "value"))
	}
}

// scan compares the variables of Scan with the columns of the query.
func (c *checker) scan(call *ast.CallExpr) {
	fn, ok := c.method(call)
	if !ok || fn.Name() != "Scan" || call.Ellipsis.IsValid() {
		return
	}
	sel, ok := ast.Unparen(call.Fun).(*ast.SelectorExpr)
	if !ok {
		return
	}
	from, ok := c.value(sel.X).(*ast.CallExpr)
	if !ok {
		return
	}
	q, _, ok := c.query(from)
	if !ok || q.columns < 0 || q.columns == len(call.Args) {
		return
	}
	if n := len(call.Args); n == 1 && strings.HasPrefix(fn.Pkg().Path(), "github.com/jackc/pgx/") {
		if _, ok := c.TypesInfo.TypeOf(call.Args[0]).Underlying().(*types.Interface); ok || q.columns > 1 {
			return // a RowScanner takes them all
		}
	}
	c.ReportRangef(call, "the query gives %s, and this reads %s, so it always fails", count(q.columns, "column"), strconv.Itoa(len(call.Args)))
}

func count(n int, what string) string {
	if n == 1 {
		return "1 " + what
	}
	if n == 0 {
		return "no " + what
	}
	return strconv.Itoa(n) + " " + what + "s"
}

func is[T any](x any) bool { _, ok := x.(T); return ok }

// A query is what can be counted in one.
type query struct {
	values  int  // placeholders
	marks   bool // they are question marks
	named   bool // some have names
	columns int  // of what it returns, -1 if that isn't certain
}

// parse reads a query as far as all databases agree. It returns nil for more than one statement.
func parse(s string) *query {
	q := &query{columns: -1}
	marks, highest := 0, 0
	depth := 0
	const (
		before = iota // a list of columns
		inside
		after
	)
	state := before
	columns, item, all, writes := 0, false, false, false
	finish := func() {
		if state == inside {
			state = after
			if item && !all {
				q.columns = columns + 1
			}
		}
	}
	word := func(b byte) bool {
		return b == '_' || b >= '0' && b <= '9' || b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z' || b >= 0x80
	}
	last := byte(0) // before this one, without spaces
	for i := 0; i < len(s); {
		b := s[i]
		rest := s[i:]
		skip := func(end string, from int) bool {
			n := strings.Index(rest[from:], end)
			if n < 0 {
				return false
			}
			i += from + n + len(end)
			return true
		}
		switch {
		case b == ' ' || b == '\t' || b == '\n' || b == '\r':
			i++
			continue
		case strings.HasPrefix(rest, "--"):
			if !skip("\n", 2) {
				i = len(s)
			}
			continue
		case strings.HasPrefix(rest, "/*"):
			if !skip("*/", 2) {
				return nil
			}
			continue
		case b == '#':
			return nil // a comment for some, an operator for others
		case b == '\'' || b == '"' || b == '`':
			if strings.Contains(rest, `\`) {
				return nil // whether it escapes depends on the database
			}
			if !skip(string(b), 1) {
				return nil
			}
			item, last = true, b
			continue
		case b == '$' && len(rest) > 1 && rest[1] >= '0' && rest[1] <= '9':
			n := 1
			for n < len(rest) && rest[n] >= '0' && rest[n] <= '9' {
				n++
			}
			v, _ := strconv.Atoi(rest[1:n])
			highest = max(highest, v)
			item, last = true, '$'
			i += n
			continue
		case b == '$' && !word(last):
			n := 1
			for n < len(rest) && word(rest[n]) {
				n++
			}
			if n == len(rest) || rest[n] != '$' {
				q.named = true // $name of SQLite
				i++
				break
			}
			if !skip(rest[:n+1], n+1) {
				return nil
			}
			item, last = true, b
			continue
		case b == '?':
			if len(rest) > 1 && (rest[1] == '|' || rest[1] == '&' || rest[1] == '?' || rest[1] >= '0' && rest[1] <= '9') {
				return nil // operators of PostgreSQL, numbers of SQLite
			}
			if next := strings.TrimSpace(rest[1:]); next != "" && next[0] == '\'' {
				return nil // PostgreSQL asks whether a key is there
			}
			marks++
			item = true
			i++
		case (b == ':' || b == '@') && len(rest) > 1 && word(rest[1]) && last != ':' && last != '@':
			q.named = true
			i++
		case b == ';':
			if strings.TrimSpace(rest[1:]) != "" {
				return nil
			}
			i++
		case b == '{' || b == '%':
			if b == '{' || len(rest) > 1 && (word(rest[1]) || rest[1] == '[') {
				return nil // a text for something else to fill in
			}
			i++
		case b == '(' || b == '[':
			depth++
			item = true
			i++
		case b == ')' || b == ']':
			depth--
			i++
		case b == ',':
			if depth == 0 && state == inside {
				columns++
			}
			i++
		case b == '*':
			// All columns, unless it multiplies.
			if next := strings.TrimSpace(rest[1:]); depth == 0 && (next == "" || next[0] == ',' || next[0] == ';' || len(next) > 4 && strings.EqualFold(next[:4], "from")) {
				all = all || state == inside
			}
			i++
		case word(b):
			n := 1
			for n < len(rest) && word(rest[n]) {
				n++
			}
			if depth == 0 && last != '.' {
				switch strings.ToUpper(rest[:n]) {
				case "SELECT", "RETURNING":
					// Of what writes only that in RETURNING comes back.
					if state == before && (!writes || rest[0] == 'R' || rest[0] == 'r') {
						state, last = inside, 0
						i += n
						continue
					}
				case "FROM", "WHERE", "UNION", "EXCEPT", "INTERSECT", "ORDER", "GROUP", "LIMIT", "INTO", "HAVING", "FOR", "WINDOW", "OFFSET":
					finish()
				case "INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE":
					writes = writes || state == before && !strings.HasPrefix(strings.TrimSpace(rest[n:]), "(")
				case "DISTINCT", "ALL":
					i += n
					continue
				case "TOP":
					all = true
				case "COPY":
					return nil // the driver may take the values in another way
				case "EXPLAIN", "CALL", "EXEC", "EXECUTE", "DO", "DECLARE", "BEGIN", "CREATE", "ALTER":
					state = after
				}
			}
			item, last = true, 'a'
			i += n
			continue
		default:
			i++
		}
		last = b
	}
	finish()
	if depth != 0 {
		return nil
	}
	q.values, q.marks = marks, marks > 0
	if highest > 0 {
		q.values, q.marks = highest, false
	}
	return q
}
