// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/constant"
	"go/parser"
	"go/scanner"
	"go/token"
	"go/types"
	"maps"
	"reflect"
	"slices"
	"strings"
	"sync"
	"unicode"

	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/stdlib"
)

// A SemadexShape finds code by its syntax tree. In its pattern `$a` stands for one expression, type,
// name or statement, `$*a` for any number of them, and `${a:T}` for an expression of type T. Other
// names mean functions, types and so on, however a file imports them, or else local names.
type SemadexShape struct {
	pattern *shapeCode
	to      *shapeCode        // nil to only find
	names   map[string]bool   // placeholders of the pattern
	words   []string          // that a file with a match has
	fixed   map[string]string // name in the pattern -> path of the package it means
	gaps    []*shapeGap       // what the new code has as the pattern has it
}

// shapeCode is Go code with placeholders, which are identifiers with one of the prefixes.
type shapeCode struct {
	text  string // that was parsed
	base  int    // position of its first byte
	from  int    // offsets in text of what the user wrote
	to    int
	expr  ast.Expr // or
	stmts []ast.Stmt
	decls []ast.Decl
	types map[string]string // of placeholders
}

const (
	onePrefix  = "semadexOne_"
	manyPrefix = "semadexMany_"
)

func shapeName(n ast.Node) (name string, many, ok bool) {
	switch x := n.(type) {
	case *ast.ExprStmt:
		return shapeName(x.X)
	case *ast.Field:
		if len(x.Names) == 0 {
			return shapeName(x.Type)
		}
	case *ast.Ident:
		if name, ok := strings.CutPrefix(x.Name, onePrefix); ok {
			return name, false, true
		}
		if name, ok := strings.CutPrefix(x.Name, manyPrefix); ok {
			return name, true, true
		}
	}
	return "", false, false
}

// encode turns placeholders into identifiers.
func encodeShape(src string) (string, map[string]string, error) {
	var out strings.Builder
	typed := make(map[string]string)
	for i := 0; i < len(src); {
		switch c := src[i]; {
		case c == '"' || c == '\'' || c == '`':
			end := i + 1
			for end < len(src) && src[end] != c {
				if src[end] == '\\' && c != '`' {
					end++
				}
				end++
			}
			end = min(end+1, len(src))
			out.WriteString(src[i:end])
			i = end
		case c == '$':
			i++
			prefix, typ := onePrefix, ""
			if i < len(src) && src[i] == '*' {
				prefix = manyPrefix
				i++
			} else if strings.HasPrefix(src[i:], "$$") { // as for other languages
				prefix = manyPrefix
				i += 2
			}
			rest := src[i:]
			braces := strings.HasPrefix(rest, "{")
			if braces {
				end := closing(rest)
				if end < 0 {
					return "", nil, errors.New("`${` without `}`; write `${name:type}`")
				}
				i += end + 1
				rest, typ, _ = strings.Cut(rest[1:end], ":")
			}
			n := strings.IndexFunc(rest, func(r rune) bool { return r != '_' && !unicode.IsLetter(r) && !unicode.IsDigit(r) })
			if n < 0 {
				n = len(rest)
			}
			if n == 0 || braces && n < len(rest) {
				return "", nil, errors.New("a placeholder is written `$name`, `$*name` for any number, or `${name:type}`")
			}
			if !braces {
				i += n
			}
			if typ = strings.TrimSpace(typ); typ != "" {
				t, err := parser.ParseExpr(typ)
				if err != nil {
					return "", nil, fmt.Errorf("`%s` is no type", typ)
				}
				typed[rest[:n]] = types.ExprString(t)
			}
			out.WriteString(prefix + rest[:n])
		default:
			out.WriteByte(c)
			i++
		}
	}
	return out.String(), typed, nil
}

// closing returns the offset of the brace that closes the one at the start.
func closing(s string) int {
	depth := 0
	for i, c := range s {
		switch c {
		case '{':
			depth++
		case '}':
			if depth--; depth == 0 {
				return i
			}
		}
	}
	return -1
}

func parseShape(src string) (*shapeCode, error) {
	src = strings.TrimSpace(src)
	text, typed, err := encodeShape(src)
	if err != nil {
		return nil, err
	}
	s := &shapeCode{text: text, to: len(text), types: typed}
	const mode = parser.SkipObjectResolution
	fset := token.NewFileSet()
	if text != "" {
		if e, err := parser.ParseExprFrom(fset, "", text, mode); err == nil {
			s.expr, s.base = e, 1
			fset.Iterate(func(f *token.File) bool { s.base = f.Base(); return false })
			return s, nil
		}
	}
	inside := func(before, after string) (*ast.File, error) {
		s.text, s.from, s.to = before+text+after, len(before), len(before)+len(text)
		f, err := parser.ParseFile(fset, "", s.text, mode)
		if err == nil {
			s.base = fset.File(f.Package).Base()
		}
		return f, err
	}
	f, asStmts := inside("package p; func _() {", "\n}")
	if asStmts == nil && len(f.Decls) == 1 {
		s.stmts = f.Decls[0].(*ast.FuncDecl).Body.List
		if len(s.stmts) == 1 {
			if d, ok := s.stmts[0].(*ast.DeclStmt); ok {
				s.stmts, s.decls = nil, []ast.Decl{d.Decl}
			}
		}
		return s, nil
	}
	f, asDecls := inside("package p; ", "\n")
	if asDecls == nil {
		s.decls = f.Decls
		return s, nil
	}
	err = asStmts
	if strings.HasPrefix(src, "func ") || strings.HasPrefix(src, "import") {
		err = asDecls
	}
	msg := err.Error()
	if list, ok := errors.AsType[scanner.ErrorList](err); ok && len(list) > 0 {
		msg = list[0].Msg
	}
	msg = strings.NewReplacer(onePrefix, "$", manyPrefix, "$*").Replace(msg)
	return nil, fmt.Errorf("`%s` is not Go code: %s", src, msg)
}

func (s *shapeCode) nodes() (out []ast.Node) {
	if s.expr != nil {
		return []ast.Node{s.expr}
	}
	for _, x := range s.stmts {
		out = append(out, x)
	}
	for _, x := range s.decls {
		out = append(out, x)
	}
	return out
}

// SemadexNewShape reads a pattern, and what is to replace it, if anything.
func SemadexNewShape(pattern string, to *string) (*SemadexShape, error) {
	p, err := parseShape(pattern)
	if err != nil {
		return nil, err
	}
	s := &SemadexShape{pattern: p, names: make(map[string]bool), fixed: make(map[string]string)}
	if to != nil {
		if s.to, err = parseShape(*to); err != nil {
			return nil, err
		}
		if p.expr != nil && s.to.expr == nil {
			p.stmts, p.expr = []ast.Stmt{&ast.ExprStmt{X: p.expr}}, nil // `log.Fatal($e)` to `return $e`
		}
	}
	if len(p.decls) > 1 {
		return nil, errors.New("a pattern can have one declaration")
	}
	solid := false
	for _, n := range p.nodes() {
		if _, _, ok := shapeName(n); !ok {
			solid = true
		}
		var visit func(n ast.Node) bool
		visit = func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.SelectorExpr:
				if x, ok := n.X.(*ast.Ident); ok {
					if _, _, is := shapeName(x); !is {
						visit(n.Sel) // the name before the dot can be missing or another in the file
						return false
					}
				}
			case *ast.Ident:
				if name, _, ok := shapeName(n); ok {
					s.names[name] = true
				} else if n.Name != "any" && !slices.Contains(s.words, n.Name) {
					s.words = append(s.words, n.Name)
				}
			}
			return true
		}
		ast.Inspect(n, visit)
	}
	if !solid {
		return nil, errors.New("the pattern matches everything; write some code in it, such as `$a.Close()`")
	}
	if s.to != nil {
		var missing string
		for _, n := range s.to.nodes() {
			ast.Inspect(n, func(n ast.Node) bool {
				if name, _, ok := shapeName(n); ok && (name == "_" || !s.names[name]) {
					missing = name
				}
				return true
			})
		}
		if missing == "_" {
			return nil, errors.New("`$_` can't be used in the new code; give it a name")
		} else if missing != "" {
			return nil, fmt.Errorf("`$%s` is in the new code but not in the pattern", missing)
		}
		of := p.gaps()
		for _, g := range s.to.gaps() {
			if slices.ContainsFunc(of, func(o *shapeGap) bool {
				return o.before == g.before && o.after == g.after && slices.Equal(o.code, g.code)
			}) {
				s.gaps = append(s.gaps, g)
			}
		}
	}
	return s, nil
}

// A shapeGap is the code between two placeholders, or before the first or after the last. Where the
// new code has the same as the pattern, what the file has there stays: its lines and comments too.
type shapeGap struct {
	before, after string // names of placeholders, or ""
	start, end    int    // offsets
	code          []string
}

func (s *shapeCode) gaps() (out []*shapeGap) {
	g := &shapeGap{start: s.from}
	end := func(name string, at int) {
		g.after, g.end, g.code = name, at, codeTokens(s.text[g.start:at])
		out = append(out, g)
	}
	for _, id := range s.placeholders() {
		name, _, _ := shapeName(id)
		end(name, int(id.Pos())-s.base)
		g = &shapeGap{before: name, start: int(id.End()) - s.base}
	}
	end("", s.to)
	return out
}

func (s *shapeCode) placeholders() (out []*ast.Ident) {
	for _, n := range s.nodes() {
		ast.Inspect(n, func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok {
				if _, _, ok := shapeName(id); ok {
					out = append(out, id)
				}
			}
			return true
		})
	}
	slices.SortFunc(out, func(a, b *ast.Ident) int { return cmp.Compare(a.Pos(), b.Pos()) })
	return slices.Compact(out)
}

// codeTokens returns the tokens of a piece of code, but not those that depend on its lines.
func codeTokens(text string) (out []string) {
	var sc scanner.Scanner
	fset := token.NewFileSet()
	sc.Init(fset.AddFile("", -1, len(text)), []byte(text), func(token.Position, string) {}, 0)
	for {
		_, tok, lit := sc.Scan()
		switch {
		case tok == token.EOF:
			return out
		case tok == token.SEMICOLON && lit == "\n":
			continue
		case (tok == token.RPAREN || tok == token.RBRACE || tok == token.RBRACK) && len(out) > 0 && out[len(out)-1] == ",":
			out = out[:len(out)-1]
		}
		if lit == "" || tok == token.SEMICOLON {
			lit = tok.String()
		}
		out = append(out, lit)
	}
}

// kept returns the places in the file of the gaps that stay as they are there.
func (s *SemadexShape) kept(f *changeFile, m *shapeMatch) map[*shapeGap][2]token.Pos {
	out := make(map[*shapeGap][2]token.Pos)
	for _, g := range s.gaps {
		start, end := m.start, m.end
		if g.before != "" {
			_, start = m.binds[g.before].extent()
		}
		if g.after != "" {
			end, _ = m.binds[g.after].extent()
		}
		if start.IsValid() && end.IsValid() && start <= end && slices.Equal(codeTokens(f.source(start, end)), g.code) {
			out[g] = [2]token.Pos{start, end}
		}
	}
	return out
}

// extent returns where the code starts and ends, if it is in one place.
func (b *bound) extent() (start, end token.Pos) {
	if b != nil && b.start.IsValid() {
		return b.start, b.end
	} else if b != nil && len(b.nodes) == 1 {
		return b.nodes[0].Pos(), b.nodes[0].End()
	}
	return token.NoPos, token.NoPos
}

// Wanted reports whether a file can have a match.
func (s *SemadexShape) Wanted(content []byte) bool {
	return !slices.ContainsFunc(s.words, func(w string) bool { return !bytes.Contains(content, []byte(w)) })
}

// At makes names mean what they mean in a file.
func (s *SemadexShape) At(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI) error {
	c := newChangeSet(ctx, snapshot)
	f, err := c.file(uri)
	if err != nil {
		return err
	}
	own := f.pkg.Types()
	scope := f.pkg.TypesInfo().Scopes[f.pgf.File]
	for _, n := range s.pattern.nodes() {
		ast.Inspect(n, func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.SelectorExpr:
				x, ok := n.X.(*ast.Ident)
				if !ok {
					break
				}
				if p, ok := scope.Lookup(x.Name).(*types.PkgName); ok {
					s.fixed[x.Name] = p.Imported().Path()
				} else if x.Name == own.Name() {
					s.fixed[x.Name] = own.Path()
				}
			case *ast.Ident:
				if own.Scope().Lookup(n.Name) != nil && s.fixed[n.Name] == "" {
					s.fixed[n.Name] = own.Path()
				}
			}
			return true
		})
	}
	return nil
}

// SemadexGenerated is why code in a generated file is not replaced.
const SemadexGenerated = "generated"

// A SemadexFound is a place with code of the shape.
type SemadexFound struct {
	URI          protocol.DocumentURI
	Line, Column int
	Text         string
	New          string
	Inside       bool              // another place around it has the new text of both
	Refused      string            // why it isn't replaced
	Means        map[string]string // names of the pattern -> packages
	Repeated     []string          // placeholders with calls that the new code has twice
	Dropped      []string          // placeholders with calls that the new code doesn't have
}

// Search looks for the shape in the files that want accepts. With a replacement it also returns the
// changes.
func (s *SemadexShape) Search(ctx context.Context, snapshot *cache.Snapshot, want func(protocol.DocumentURI) bool) ([]SemadexFound, []protocol.DocumentChange, error) {
	all, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, nil, err
	}
	// The variant for tests has all files of a package.
	slices.SortFunc(all, func(a, b *metadata.Package) int {
		return cmp.Or(cmp.Compare(len(b.CompiledGoFiles), len(a.CompiledGoFiles)), cmp.Compare(a.ID, b.ID))
	})
	in := make(map[protocol.DocumentURI]metadata.PackageID)
	need := make(map[metadata.PackageID]bool)
	for _, mp := range all {
		if mp.IsIntermediateTestVariant() {
			continue
		}
		files := mp.CompiledGoFiles
		if len(files) == 0 {
			files = mp.GoFiles // the C compiler failed
		}
		for _, uri := range files {
			if _, ok := in[uri]; ok || !want(uri) {
				continue
			}
			fh, err := snapshot.ReadFile(ctx, uri)
			if err != nil {
				return nil, nil, err
			}
			if src, err := fh.Content(); err == nil && s.Wanted(src) {
				in[uri], need[mp.ID] = mp.ID, true
			}
		}
	}
	var mu sync.Mutex
	var found []SemadexFound
	var changes []protocol.DocumentChange
	var failed error
	err = snapshot.SemadexEach(ctx, slices.Sorted(maps.Keys(need)), func(pkg *cache.Package) {
		for _, pgf := range pkg.CompiledGoFiles() {
			if in[pgf.URI] != pkg.Metadata().ID {
				continue
			}
			here, change, err := s.searchFile(ctx, snapshot, pkg, pgf)
			mu.Lock()
			found = append(found, here...)
			if change != nil {
				changes = append(changes, *change)
			}
			failed = cmp.Or(failed, err)
			mu.Unlock()
		}
	})
	if err = cmp.Or(err, failed, ctx.Err()); err != nil {
		return nil, nil, err
	}
	slices.SortStableFunc(found, func(a, b SemadexFound) int {
		return cmp.Or(cmp.Compare(a.URI, b.URI), cmp.Compare(a.Line, b.Line), cmp.Compare(a.Column, b.Column))
	})
	slices.SortFunc(changes, func(a, b protocol.DocumentChange) int {
		return cmp.Compare(a.TextDocumentEdit.TextDocument.URI, b.TextDocumentEdit.TextDocument.URI)
	})
	return found, changes, nil
}

// A bound is the code that a placeholder stands for.
type bound struct {
	nodes      []ast.Node
	start, end token.Pos
	whole      bool // all there is between braces or parentheses, so comments there belong to it
	dots       bool // ends with `...`
}

type shapeMatch struct {
	node       ast.Node // the first one
	parent     ast.Node
	start, end token.Pos
	binds      map[string]*bound
	means      map[string]*types.Package
}

type matcher struct {
	shape *SemadexShape
	pkg   *types.Package
	info  *types.Info
	binds map[string]*bound
	means map[string]*types.Package
	plain bool // the pattern is code of the file itself
}

func (s *SemadexShape) matches(pkg *cache.Package, pgf *parsego.File) (out []*shapeMatch) {
	var m *matcher
	reset := func() {
		m = &matcher{shape: s, pkg: pkg.Types(), info: pkg.TypesInfo(), binds: make(map[string]*bound), means: make(map[string]*types.Package)}
	}
	add := func(first, last, parent ast.Node) {
		out = append(out, &shapeMatch{first, parent, first.Pos(), last.End(), m.binds, m.means})
	}
	_, single := s.pattern.expr.(*ast.Ident)
	for cur := range pgf.Cursor().Preorder() {
		n := cur.Node()
		var list []ast.Stmt
		switch n := n.(type) {
		case *ast.ParenExpr:
			continue
		case *ast.BlockStmt:
			list = n.List
		case *ast.CaseClause:
			list = n.Body
		case *ast.CommClause:
			list = n.Body
		case *ast.Ident:
			if single && pkg.TypesInfo().Defs[n] != nil {
				continue
			}
			if sel, ok := cur.Parent().Node().(*ast.SelectorExpr); ok && cur.ParentEdgeKind() == edge.SelectorExpr_Sel && m.qualifies(pkg.TypesInfo(), sel) != nil {
				continue // the selector was looked at
			}
		}
		if len(s.pattern.stmts) > 1 {
			for i := 0; i < len(list); {
				reset()
				if n, ok := m.list(stmtNodes(s.pattern.stmts), stmtNodes(list[i:]), false); ok && n > 0 {
					add(list[i], list[i+n-1], cur.Node())
					i += n
				} else {
					i++
				}
			}
			continue
		}
		var p ast.Node
		switch n.(type) {
		case ast.Expr:
			if s.pattern.expr != nil {
				p = s.pattern.expr
			}
		case ast.Stmt:
			if len(s.pattern.stmts) == 1 {
				p = s.pattern.stmts[0]
			}
		case ast.Decl:
			if len(s.pattern.decls) == 1 {
				p = s.pattern.decls[0]
			}
		}
		if p == nil {
			continue
		}
		if reset(); m.node(p, n) {
			add(n, n, cur.Parent().Node())
		}
	}
	return out
}

func stmtNodes(list []ast.Stmt) []ast.Node {
	out := make([]ast.Node, len(list))
	for i, s := range list {
		out[i] = s
	}
	return out
}

// qualifies returns the package if the expression is a name of another package, such as fmt.Print.
func (*matcher) qualifies(info *types.Info, e *ast.SelectorExpr) *types.PkgName {
	if x, ok := e.X.(*ast.Ident); ok {
		p, _ := info.Uses[x].(*types.PkgName)
		return p
	}
	return nil
}

func isNil(n ast.Node) bool { return n == nil || reflect.ValueOf(n).IsNil() }

func (m *matcher) node(p, c ast.Node) bool {
	if fields, ok := p.(*ast.FieldList); ok {
		other, _ := c.(*ast.FieldList)
		_, ok := m.list(fieldNodes(fields), fieldNodes(other), true)
		return ok
	}
	if isNil(p) || isNil(c) {
		return isNil(p) && isNil(c)
	}
	if !m.plain {
		if name, many, ok := shapeName(p); ok {
			_, stmt := p.(ast.Stmt)
			if _, isStmt := c.(ast.Stmt); many || stmt != isStmt {
				return false
			}
			return m.bind(name, &bound{nodes: []ast.Node{c}, start: c.Pos(), end: c.End()})
		}
	}
	if x, ok := p.(ast.Expr); ok {
		y, ok := c.(ast.Expr)
		if !ok {
			return false
		}
		p, c = ast.Unparen(x), ast.Unparen(y)
	}
	switch p := p.(type) {
	case *ast.Ident:
		return m.ident(p, c)
	case *ast.SelectorExpr:
		if x, ok := p.X.(*ast.Ident); ok && !m.plain {
			if _, _, is := shapeName(x); !is {
				return m.selector(p, x.Name, c)
			}
		}
	case *ast.BasicLit:
		c, ok := c.(*ast.BasicLit)
		return ok && p.Kind == c.Kind && (p.Value == c.Value || constant.Compare(constant.MakeFromLiteral(p.Value, p.Kind, 0), token.EQL, constant.MakeFromLiteral(c.Value, c.Kind, 0)))
	case *ast.InterfaceType:
		if id, ok := c.(*ast.Ident); ok {
			return p.Methods.NumFields() == 0 && id.Name == "any" && universal(m.info.Uses[id])
		}
	case *ast.CompositeLit:
		if c, ok := c.(*ast.CompositeLit); ok && keyed(p.Elts) {
			return m.node(p.Type, c.Type) && m.keyed(p.Elts, c.Elts)
		}
	case *ast.CallExpr:
		c, ok := c.(*ast.CallExpr)
		if !ok {
			return false
		}
		name, many := "", false
		if n := len(p.Args); n > 0 && !m.plain {
			name, many, _ = shapeName(p.Args[n-1])
		}
		if p.Ellipsis.IsValid() != c.Ellipsis.IsValid() && !(many && c.Ellipsis.IsValid()) || !m.fields(p, c) {
			return false
		}
		if b := m.binds[name]; many && b != nil {
			if c.Ellipsis.IsValid() && !p.Ellipsis.IsValid() && len(b.nodes) > 0 {
				b.end, b.dots = c.Ellipsis+3, true
			}
			if len(p.Args) == 1 {
				b.start, b.end, b.whole = c.Lparen+1, c.Rparen, true
			}
		}
		return true
	case *ast.BlockStmt:
		c, ok := c.(*ast.BlockStmt)
		if !ok || !m.fields(p, c) {
			return false
		}
		if len(p.List) == 1 && !m.plain {
			if name, many, ok := shapeName(p.List[0]); ok && many && m.binds[name] != nil {
				b := m.binds[name]
				b.start, b.end, b.whole = c.Lbrace+1, c.Rbrace, true
			}
		}
		return true
	}
	return m.fields(p, c)
}

func universal(o types.Object) bool { return o != nil && o.Parent() == types.Universe }

func (m *matcher) ident(p *ast.Ident, c ast.Node) bool {
	if !m.plain && types.Universe.Lookup(p.Name) == nil {
		if sel, ok := c.(*ast.SelectorExpr); ok {
			q := m.qualifies(m.info, sel)
			return q != nil && sel.Sel.Name == p.Name && m.mean(p.Name, q.Imported())
		}
	}
	id, ok := c.(*ast.Ident)
	if !ok {
		i, ok := c.(*ast.InterfaceType)
		return ok && p.Name == "any" && i.Methods.NumFields() == 0
	}
	obj := m.info.ObjectOf(id)
	if m.plain {
		return p.Name == id.Name && m.info.ObjectOf(p) == obj
	}
	if p.Name != id.Name {
		return false
	}
	if obj == nil || obj.Parent() == nil {
		return true // a label, field or method
	}
	if types.Universe.Lookup(p.Name) != nil {
		return universal(obj)
	}
	if obj.Pkg() != nil && obj.Parent() == obj.Pkg().Scope() {
		return m.mean(p.Name, obj.Pkg())
	}
	return m.shape.fixed[p.Name] == ""
}

// selector matches `name.member`, where the name is that of a package or of a value.
func (m *matcher) selector(p *ast.SelectorExpr, name string, c ast.Node) bool {
	switch c := c.(type) {
	case *ast.SelectorExpr:
		if q := m.qualifies(m.info, c); q != nil {
			return (q.Imported().Name() == name || q.Name() == name) && m.member(p.Sel, c.Sel) && m.mean(name, q.Imported())
		}
		if id, ok := c.X.(*ast.Ident); ok && id.Name == name && m.isMember(name, p.Sel.Name) {
			return false // a variable with the name of the package
		}
		return m.node(p.X, c.X) && m.node(p.Sel, c.Sel)
	case *ast.Ident: // in the package itself, or after `import .`
		obj := m.info.ObjectOf(c)
		if obj == nil || obj.Pkg() == nil || obj.Parent() != obj.Pkg().Scope() || obj.Pkg().Name() != name {
			return false
		}
		return m.member(p.Sel, c) && m.mean(name, obj.Pkg())
	}
	return false
}

func (m *matcher) member(p, c *ast.Ident) bool {
	if _, _, ok := shapeName(p); ok {
		return m.node(p, c)
	}
	return p.Name == c.Name
}

// isMember reports whether a package of that name has the member.
func (m *matcher) isMember(pkg, member string) bool {
	if near(m.pkg, func(p *types.Package) bool { return p.Name() == pkg && p.Scope().Lookup(member) != nil }) != nil {
		return true
	}
	for path, symbols := range stdlib.PackageSymbols {
		if path[strings.LastIndexByte(path, '/')+1:] == pkg && slices.ContainsFunc(symbols, func(s stdlib.Symbol) bool { return s.Name == member }) {
			return true
		}
	}
	return false
}

// mean notes what a name of the pattern means here.
func (m *matcher) mean(name string, pkg *types.Package) bool {
	if want := m.shape.fixed[name]; want != "" && want != pkg.Path() {
		return false
	}
	if old := m.means[name]; old != nil && old.Path() != pkg.Path() {
		return false
	}
	m.means[name] = pkg
	return true
}

func (m *matcher) bind(name string, b *bound) bool {
	if want := m.shape.pattern.types[name]; want != "" {
		for _, n := range b.nodes {
			if e, ok := n.(ast.Expr); !ok || !m.hasType(e, want) {
				return false
			}
		}
	}
	for _, n := range b.nodes {
		if id, ok := n.(*ast.Ident); ok {
			if _, is := m.info.Uses[id].(*types.PkgName); is {
				return false
			}
		}
	}
	if name == "_" {
		return true
	}
	if old := m.binds[name]; old != nil {
		same := &matcher{shape: m.shape, pkg: m.pkg, info: m.info, plain: true}
		return slices.EqualFunc(old.nodes, b.nodes, same.node)
	}
	m.binds[name] = b
	return true
}

func (m *matcher) hasType(e ast.Expr, want string) bool {
	tv, ok := m.info.Types[e]
	if !ok {
		obj, isVar := m.info.ObjectOf(identOf(e)).(*types.Var)
		if !isVar {
			return false
		}
		tv.Type = obj.Type()
	} else if tv.IsType() || tv.IsNil() {
		return false
	}
	t := tv.Type
	if t == nil {
		return false
	}
	names := []types.Qualifier{(*types.Package).Name, func(*types.Package) string { return "" }}
	for _, t := range []types.Type{t, types.Default(t)} {
		for _, q := range names {
			if s := types.TypeString(t, q); s == want || strings.ReplaceAll(s, "interface{}", "any") == want {
				return true
			}
		}
	}
	// An interface stands for what implements it.
	var obj types.Object
	if pkg, member, ok := strings.Cut(want, "."); !ok {
		_, obj = m.pkg.Scope().LookupParent(want, token.NoPos)
	} else if pkg == m.pkg.Name() {
		obj = m.pkg.Scope().Lookup(member)
	} else if p := near(m.pkg, func(p *types.Package) bool { return p.Name() == pkg && p.Scope().Lookup(member) != nil }); p != nil {
		obj = p.Scope().Lookup(member)
	}
	if tn, ok := obj.(*types.TypeName); ok {
		if i, ok := tn.Type().Underlying().(*types.Interface); ok && i.NumMethods() > 0 && t != types.Typ[types.UntypedNil] {
			return types.Implements(t, i)
		}
	}
	return false
}

func identOf(e ast.Expr) *ast.Ident {
	id, _ := e.(*ast.Ident)
	return id
}

// fieldNodes returns the parameters, results or fields, each with one name at most.
func fieldNodes(l *ast.FieldList) (out []ast.Node) {
	if l == nil {
		return nil
	}
	for _, f := range l.List {
		if len(f.Names) < 2 {
			out = append(out, f)
			continue
		}
		for _, n := range f.Names {
			out = append(out, &ast.Field{Names: []*ast.Ident{n}, Type: f.Type, Tag: f.Tag})
		}
	}
	return out
}

// list matches a list. It returns how many elements were used, which are all if whole is set.
func (m *matcher) list(ps, cs []ast.Node, whole bool) (int, bool) {
	if len(ps) == 0 {
		return 0, !whole || len(cs) == 0
	}
	name, many, _ := shapeName(ps[0])
	if !many || m.plain {
		if len(cs) == 0 || !m.node(ps[0], cs[0]) {
			return 0, false
		}
		n, ok := m.list(ps[1:], cs[1:], whole)
		return n + 1, ok
	}
	first := 0
	if len(ps) == 1 {
		first = len(cs)
	}
	for n := first; n <= len(cs); n++ {
		binds, means := maps.Clone(m.binds), maps.Clone(m.means)
		b := &bound{nodes: cs[:n]}
		if n > 0 {
			b.start, b.end = cs[0].Pos(), cs[n-1].End()
		}
		if m.bind(name, b) {
			if more, ok := m.list(ps[1:], cs[n:], whole); ok {
				return n + more, true
			}
		}
		m.binds, m.means = binds, means
	}
	return 0, false
}

func keyed(elts []ast.Expr) bool {
	any := false
	for _, e := range elts {
		if _, many, _ := shapeName(e); many {
			continue
		}
		if _, ok := e.(*ast.KeyValueExpr); !ok {
			return false
		}
		any = true
	}
	return any
}

// keyed matches `Name: value` elements in any order.
func (m *matcher) keyed(ps, cs []ast.Expr) bool {
	rest := slices.Clone(cs)
	var more *string
	for _, p := range ps {
		if name, many, _ := shapeName(p); many && !m.plain {
			more = &name
			continue
		}
		found := false
		for i, c := range rest {
			binds, means := maps.Clone(m.binds), maps.Clone(m.means)
			if found = m.node(p, c); found {
				rest = slices.Delete(rest, i, i+1)
				break
			}
			m.binds, m.means = binds, means
		}
		if !found {
			return false
		}
	}
	if more == nil {
		return len(rest) == 0
	}
	b := &bound{}
	for _, e := range rest {
		b.nodes = append(b.nodes, e)
	}
	if n := len(rest); n > 0 {
		b.start, b.end = rest[0].Pos(), rest[n-1].End()
		if slices.Index(cs, rest[n-1])-slices.Index(cs, rest[0]) != n-1 {
			b.start, b.end = token.NoPos, token.NoPos // not side by side
		}
	}
	return m.bind(*more, b)
}

var (
	nodeType = reflect.TypeFor[ast.Node]()
	posType  = reflect.TypeFor[token.Pos]()
)

// fields compares two nodes of the same kind part by part, without positions and comments.
func (m *matcher) fields(p, c ast.Node) bool {
	x, y := reflect.ValueOf(p).Elem(), reflect.ValueOf(c).Elem()
	if x.Type() != y.Type() {
		return false
	}
	for i := range x.NumField() {
		f := x.Type().Field(i)
		a, b := x.Field(i), y.Field(i)
		switch {
		case f.Type == posType:
			if f.Name == "Assign" && a.Interface().(token.Pos).IsValid() != b.Interface().(token.Pos).IsValid() {
				return false // `type A = B` and `type A B`
			}
		case f.Name == "Incomplete" || f.Name == "Implicit" || f.Name == "Obj" || f.Type == reflect.TypeFor[*ast.CommentGroup]():
		case f.Name == "Recv" && a.IsNil() != b.IsNil():
			return false
		case f.Name == "Tag" && a.IsNil():
		case f.Name == "Names" && a.Len() == 0:
		case f.Type.Kind() == reflect.Slice && f.Type.Elem().Implements(nodeType):
			nodes := func(v reflect.Value) []ast.Node {
				out := make([]ast.Node, v.Len())
				for i := range out {
					out[i] = v.Index(i).Interface().(ast.Node)
				}
				return out
			}
			if _, ok := m.list(nodes(a), nodes(b), true); !ok {
				return false
			}
		case f.Type.Implements(nodeType):
			v, _ := a.Interface().(ast.Node)
			w, _ := b.Interface().(ast.Node)
			if !m.node(v, w) {
				return false
			}
		case f.Type.Comparable():
			if a.Interface() != b.Interface() {
				return false
			}
		}
	}
	return true
}

func (s *SemadexShape) searchFile(ctx context.Context, snapshot *cache.Snapshot, pkg *cache.Package, pgf *parsego.File) ([]SemadexFound, *protocol.DocumentChange, error) {
	matches := s.matches(pkg, pgf)
	if len(matches) == 0 {
		return nil, nil, nil
	}
	c := newChangeSet(ctx, snapshot)
	f := &changeFile{pkg: pkg, pgf: pgf, imports: make(map[string]string)}
	refused := ""
	switch {
	case s.to == nil:
	case ast.IsGenerated(pgf.File):
		refused = SemadexGenerated
	case pgf.Fixed() || len(pkg.ParseErrors()) > 0:
		refused = "syntax errors in its package"
	}
	r := &shapeWriter{c: c, f: f, shape: s, done: make(map[[2]token.Pos]*shapeMatch)}
	out := make([]SemadexFound, len(matches))
	rewrites := make([]*rewrite, len(matches))
	for i, m := range matches {
		at, err := pgf.PosPosition(m.start)
		if err != nil {
			return nil, nil, err
		}
		out[i] = SemadexFound{URI: pgf.URI, Line: int(at.Line) + 1, Column: int(at.Character) + 1, Text: f.source(m.start, m.end), Means: make(map[string]string), Refused: refused}
		for name, p := range m.means {
			out[i].Means[name] = p.Path()
		}
		if s.to == nil || refused != "" {
			continue
		}
		kept := s.kept(f, m)
		inGap := func(g *ast.CommentGroup) bool {
			for _, at := range kept {
				if at[0] <= g.Pos() && g.End() <= at[1] {
					return true
				}
			}
			return false
		}
		for _, g := range pgf.File.Comments {
			if g.Pos() >= m.start && g.End() <= m.end && !m.keeps(g) && !inGap(g) {
				out[i].Refused = "a comment in it would be lost"
			}
		}
		if out[i].Refused != "" {
			continue
		}
		text, err := r.write(m, kept)
		if err != nil {
			out[i].Refused = err.Error()
			continue
		}
		rewrites[i] = &rewrite{m.start, m.end, text}
		if len(s.to.nodes()) == 0 {
			rewrites[i].start, rewrites[i].end = f.wholeLines(m.start, m.end)
		}
		r.done[[2]token.Pos{m.start, m.end}] = m
		out[i].Repeated, out[i].Dropped = s.counts(m)
	}
	if s.to == nil {
		return out, nil, nil
	}
	for _, w := range rewrites {
		if w != nil {
			r.rewrites = append(r.rewrites, w)
		}
	}
	if len(r.rewrites) == 0 {
		return out, nil, nil
	}
	slices.SortStableFunc(r.rewrites, func(a, b *rewrite) int { return cmp.Or(cmp.Compare(a.start, b.start), cmp.Compare(b.end, a.end)) })
	inside := make(map[*rewrite]bool)
	var around token.Pos
	for _, w := range r.rewrites {
		if w.end <= around {
			inside[w] = true
			continue
		}
		around = w.end
		f.rewrites = append(f.rewrites, *w)
	}
	for i, w := range rewrites {
		if w != nil {
			if out[i].Inside = inside[w]; !out[i].Inside {
				out[i].New = w.text()
			}
		}
	}
	change, err := c.change(pgf.URI, f, []byte(f.text(pgf.File.FileStart, pgf.File.FileEnd)))
	if err != nil {
		for i := range out {
			out[i].Refused = cmp.Or(out[i].Refused, err.Error())
		}
		return out, nil, nil
	}
	return out, change, nil
}

// wholeLines widens a range to the end of its last line if nothing else is on its lines.
func (f *changeFile) wholeLines(start, end token.Pos) (token.Pos, token.Pos) {
	from, to := f.pgf.Tok.Offset(start), f.pgf.Tok.Offset(end)
	src := f.pgf.Src
	for from > 0 && (src[from-1] == ' ' || src[from-1] == '\t') {
		from--
	}
	for to < len(src) && (src[to] == ' ' || src[to] == '\t' || src[to] == '\r') {
		to++
	}
	if from > 0 && src[from-1] == '\n' && to < len(src) && src[to] == '\n' {
		return f.pgf.Tok.Pos(from), f.pgf.Tok.Pos(to + 1)
	}
	return start, end
}

// keeps reports whether a placeholder stands for code with the comment.
func (m *shapeMatch) keeps(g *ast.CommentGroup) bool {
	for _, b := range m.binds {
		if b.start.IsValid() && b.start <= g.Pos() && g.End() <= b.end {
			return true
		}
		for _, n := range b.nodes {
			if n.Pos() <= g.Pos() && g.End() <= n.End() {
				return true
			}
		}
	}
	return false
}

// counts returns the placeholders whose calls would happen more than once, or no more.
func (s *SemadexShape) counts(m *shapeMatch) (repeated, dropped []string) {
	uses := make(map[string]int)
	for _, n := range s.to.nodes() {
		ast.Inspect(n, func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok {
				if name, _, ok := shapeName(id); ok {
					uses[name]++
				}
			}
			return true
		})
	}
	for name, b := range m.binds {
		calls := slices.ContainsFunc(b.nodes, func(n ast.Node) bool {
			_, stmt := n.(ast.Stmt)
			found := false
			ast.Inspect(n, func(n ast.Node) bool {
				switch n := n.(type) {
				case *ast.CallExpr:
					found = true
				case *ast.UnaryExpr:
					found = found || n.Op == token.ARROW
				case *ast.FuncLit:
					return false
				}
				return !found
			})
			return found && !stmt
		})
		if calls && uses[name] > 1 {
			repeated = append(repeated, name)
		} else if calls && uses[name] == 0 {
			dropped = append(dropped, name)
		}
	}
	return repeated, dropped
}

// A shapeWriter writes the new code for matches in a file.
type shapeWriter struct {
	c     *changeSet
	f     *changeFile
	shape *SemadexShape
	done  map[[2]token.Pos]*shapeMatch

	rewrites []*rewrite // by place, outer before inner
}

type shapePiece struct {
	start, end int // offsets in the replacement
	text       func() string
}

func (r *shapeWriter) write(m *shapeMatch, kept map[*shapeGap][2]token.Pos) (func() string, error) {
	to := r.shape.to
	var pieces []shapePiece
	put := func(start, end token.Pos, text func() string) {
		pieces = append(pieces, shapePiece{int(start) - to.base, int(end) - to.base, text})
	}
	fixed := func(s string) func() string { return func() string { return s } }
	own := r.f.pkg.Types()
	for g, at := range kept {
		if g.start < g.end || at[0] < at[1] {
			pieces = append(pieces, shapePiece{g.start, g.end, fixed(r.f.source(at[0], at[1]))})
		}
	}
	stays := func(at int) bool {
		for g := range kept {
			if g.start <= at && at < g.end {
				return true
			}
		}
		return false
	}
	around := func(start, end int) bool { // what is around a placeholder stays
		before, after := false, false
		for g := range kept {
			before = before || g.end == start
			after = after || g.start == end
		}
		return before && after
	}
	var failed error
	name := func(id *ast.Ident, end token.Pos, member string) {
		if stays(int(id.Pos()) - to.base) {
			return
		}
		// A name of the pattern means the same here; another is what it is in the file.
		if p := m.means[id.Name]; p != nil {
			prefix := ""
			if p.Path() != own.Path() {
				prefix = r.f.qualify(p.Path(), p.Name(), member, m.start)
			}
			put(id.Pos(), end, fixed(prefix))
			return
		}
		if member == id.Name || types.Universe.Lookup(id.Name) != nil {
			return
		}
		if s := own.Scope().Innermost(m.start); s != nil && scopeHas(s, id.Name, m.start) {
			return
		}
		if id.Name == own.Name() && own.Scope().Lookup(member) != nil {
			put(id.Pos(), end, fixed(""))
			return
		}
		path, err := r.c.findPackage(r.f, id.Name, member)
		if err != nil {
			failed = err
			return
		}
		put(id.Pos(), end, fixed(r.f.qualify(path, id.Name, member, m.start)))
	}
	for _, n := range to.nodes() {
		var stack []ast.Node
		ast.Inspect(n, func(n ast.Node) bool {
			if n == nil {
				stack = stack[:len(stack)-1]
				return true
			}
			var parent ast.Node
			if len(stack) > 0 {
				parent = stack[len(stack)-1]
			}
			stack = append(stack, n)
			id, ok := n.(*ast.Ident)
			if !ok {
				return true
			}
			if ph, _, ok := shapeName(id); ok {
				b := m.binds[ph]
				alone := false
				switch p := parent.(type) {
				case *ast.CallExpr:
					alone = len(p.Args) == 1 && p.Args[0] == id
				case *ast.CompositeLit:
					alone = len(p.Elts) == 1 && p.Elts[0] == id
				case *ast.ExprStmt:
					block, ok := stack[max(0, len(stack)-3)].(*ast.BlockStmt)
					alone = ok && len(block.List) == 1
				}
				if b.dots {
					if call, ok := parent.(*ast.CallExpr); !ok || len(call.Args) == 0 || call.Args[len(call.Args)-1] != id {
						failed = errors.New("arguments with `...` have to be the last")
					}
				}
				put(id.Pos(), id.End(), func() string {
					if before, after := int(id.Pos())-to.base, int(id.End())-to.base; around(before, after) {
						if from, end := b.extent(); from.IsValid() && !r.replaced(b) {
							return r.text(from, end)
						}
					}
					return r.bound(b, parent, id, alone)
				})
				return true
			}
			switch p := parent.(type) {
			case *ast.SelectorExpr:
				if p.Sel == id {
					return true
				}
				name(id, p.Sel.Pos(), p.Sel.Name)
				return true
			case *ast.KeyValueExpr:
				if p.Key == id {
					return true
				}
			case *ast.Field:
				if slices.Contains(p.Names, id) {
					return true
				}
			}
			name(id, id.Pos(), id.Name)
			return true
		})
	}
	if failed != nil {
		return nil, failed
	}
	slices.SortFunc(pieces, func(a, b shapePiece) int { return cmp.Or(cmp.Compare(a.start, b.start), cmp.Compare(a.end, b.end)) })
	return sync.OnceValue(func() string {
		var out strings.Builder
		at := to.from
		for _, p := range pieces {
			between := to.text[at:p.start]
			text := p.text()
			at = p.end
			if text == "" && strings.HasPrefix(to.text[p.start:], manyPrefix) {
				// Nothing stands for it, so one comma next to it goes too.
				if after := strings.TrimLeft(to.text[at:to.to], " \t\n"); strings.HasPrefix(after, ",") {
					at = to.to - len(strings.TrimLeft(after[1:], " \t\n"))
				} else if before := strings.TrimRight(between, " \t\n"); strings.HasSuffix(before, ",") {
					between = before[:len(before)-1]
				}
			}
			out.WriteString(between)
			out.WriteString(text)
		}
		out.WriteString(to.text[at:to.to])
		text := strings.TrimRight(out.String(), " \t") // `return $*a` of nothing
		if e, ok := m.node.(ast.Expr); ok && r.shape.pattern.expr != nil && needsParens(r.top(e), m.parent, e) && !sameLit(e, r.top(e)) {
			text = "(" + text + ")"
		}
		return text
	}), nil
}

// bound returns the code that a placeholder stands for, as it is to be written below parent, where it
// can be alone between braces or parentheses.
func (r *shapeWriter) bound(b *bound, parent ast.Node, at ast.Expr, alone bool) string {
	if b.whole {
		text := r.text(b.start, b.end)
		if alone {
			return text // on its lines
		}
		if text = strings.TrimSuffix(strings.TrimSpace(text), ","); strings.Contains(text[strings.LastIndexByte(text, '\n')+1:], "//") {
			text += "\n"
		}
		return text
	}
	if len(b.nodes) == 0 {
		return ""
	}
	if e, ok := b.nodes[0].(ast.Expr); ok && len(b.nodes) == 1 && !b.dots {
		if p, ok := e.(*ast.ParenExpr); ok {
			switch parent.(type) {
			case *ast.BinaryExpr, *ast.UnaryExpr, *ast.StarExpr:
				return "(" + r.text(p.X.Pos(), p.X.End()) + ")" // as it was
			}
			e = ast.Unparen(e)
		}
		text := r.text(e.Pos(), e.End())
		if needsParens(r.top(e), parent, at) {
			return "(" + text + ")"
		}
		return text
	}
	if !b.start.IsValid() {
		var all []string
		for _, n := range b.nodes {
			all = append(all, r.text(n.Pos(), n.End()))
		}
		return strings.Join(all, ", ")
	}
	return strings.TrimSpace(r.text(b.start, b.end))
}

// sameLit reports whether both are composite literals, so one can stand where the other did.
func sameLit(e, to ast.Expr) bool {
	_, was := e.(*ast.CompositeLit)
	_, is := to.(*ast.CompositeLit)
	return was && is
}

// replaced reports whether the code of a placeholder is itself a match, so it can need other parentheses.
func (r *shapeWriter) replaced(b *bound) bool {
	if len(b.nodes) != 1 {
		return false
	}
	e, ok := b.nodes[0].(ast.Expr)
	return ok && r.top(e) != ast.Unparen(e)
}

// text returns code with the matches in it replaced, also if it is one itself. It does what
// [changeFile.text] does, in less time where there are thousands.
func (r *shapeWriter) text(start, end token.Pos) string {
	i, _ := slices.BinarySearchFunc(r.rewrites, start, func(w *rewrite, start token.Pos) int { return cmp.Compare(w.start, start) })
	var out strings.Builder
	at := start
	for ; i < len(r.rewrites) && r.rewrites[i].start < end; i++ {
		if w := r.rewrites[i]; w.start >= at && w.end <= end {
			out.WriteString(r.f.source(at, w.start))
			out.WriteString(w.text())
			at = w.end
		}
	}
	out.WriteString(r.f.source(at, end))
	return out.String()
}

// top returns the expression that decides whether what replaces e needs parentheses.
func (r *shapeWriter) top(e ast.Expr) ast.Expr {
	e = ast.Unparen(e)
	m := r.done[[2]token.Pos{e.Pos(), e.End()}]
	if m == nil || r.shape.to.expr == nil || r.shape.pattern.expr == nil {
		return e
	}
	to := r.shape.to.expr
	if name, _, ok := shapeName(to); ok {
		if n := m.binds[name].nodes; len(n) == 1 {
			if x, ok := n[0].(ast.Expr); ok {
				return r.top(x)
			}
		}
	}
	return to
}

// needsParens reports whether an expression has to be in parentheses in the place of another.
func needsParens(e ast.Expr, parent ast.Node, at ast.Expr) bool {
	const unary, primary = token.UnaryPrec, token.HighestPrec
	prec := primary
	switch e := e.(type) {
	case *ast.BinaryExpr:
		prec = e.Op.Precedence()
	case *ast.UnaryExpr, *ast.StarExpr:
		prec = unary
	case *ast.FuncType, *ast.ChanType:
		prec = unary
	case *ast.CompositeLit:
		switch p := parent.(type) {
		case *ast.IfStmt, *ast.ForStmt, *ast.SwitchStmt, *ast.RangeStmt:
			return true
		case *ast.BinaryExpr:
			return true // it may stand in the head of an `if`
		case *ast.CallExpr:
			return p.Fun == at
		}
	}
	switch p := parent.(type) {
	case *ast.BinaryExpr:
		return prec < p.Op.Precedence() || prec == p.Op.Precedence() && p.Y == at
	case *ast.UnaryExpr:
		u, ok := e.(*ast.UnaryExpr)
		return prec < unary || ok && u.Op == p.Op
	case *ast.StarExpr:
		return prec < unary
	case *ast.SelectorExpr:
		return p.X == at && prec < primary
	case *ast.IndexExpr:
		return p.X == at && prec < primary
	case *ast.SliceExpr:
		return p.X == at && prec < primary
	case *ast.TypeAssertExpr:
		return p.X == at && prec < primary
	case *ast.CallExpr:
		return p.Fun == at && prec < primary
	}
	return false
}
