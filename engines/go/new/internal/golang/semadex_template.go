// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"fmt"
	"go/ast"
	"go/constant"
	"go/token"
	"go/types"
	"io/fs"
	"maps"
	"os"
	pathpkg "path"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"text/template/parse"
	"unicode/utf8"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// SemadexTemplates is what the Go code of a workspace does with text/template and html/template:
// which templates it loads, from files and from strings, and what the names in them mean, given the
// data that they are executed with.
//
// The analysis follows templates through variables, fields, parameters and results, and data
// through parameters of an interface type. Where it loses track it knows less, and says nothing.
type SemadexTemplates struct {
	Files    map[protocol.DocumentURI]bool
	Uses     []SemadexTemplateUse
	Problems map[protocol.DocumentURI][]*cache.Diagnostic
}

// A SemadexTemplateUse is a name in a template, or the name of a template in Go code.
type SemadexTemplateUse struct {
	Loc      protocol.Location
	Name     string
	Decl     protocol.Location // in Go code, or of a template: where it is defined
	Type     string            // of a field, method or function, as Go writes it
	Template bool              // whether it is a template's name
	Key      bool              // whether it is a key of a FuncMap, which may differ from the function's name
}

const (
	textTemplate = "text/template"
	htmlTemplate = "html/template"
)

var templateMemo struct {
	sync.Mutex
	of  map[string]*SemadexTemplates // by view
	key map[string]string
}

// SemadexTemplatesOf analyzes the templates of a workspace. The answer is kept until something that
// it depends on changes.
func SemadexTemplatesOf(ctx context.Context, snapshot *cache.Snapshot) (*SemadexTemplates, error) {
	mps, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, err
	}
	// The widest package per path has the tests too.
	widest := make(map[metadata.PackagePath]*metadata.Package)
	for _, mp := range mps {
		if w := widest[mp.PkgPath]; w == nil || len(mp.CompiledGoFiles) > len(w.CompiledGoFiles) {
			widest[mp.PkgPath] = mp
		}
	}
	a := &templates{
		ctx: ctx, snapshot: snapshot,
		loaded:   make(map[metadata.PackagePath]*cache.Package),
		values:   make(map[string][]expression),
		structs:  make(map[string]expression),
		changes:  make(map[string][]expression),
		calls:    make(map[string][]call),
		contents: make(map[protocol.DocumentURI]*protocol.Mapper),
		seen:     make(map[SemadexTemplateUse]bool),
		found:    make(map[found]*outcome),
		visited:  make(map[string]bool), busy: make(map[ast.Expr]bool), open: make(map[metadata.PackagePath]bool), good: make(map[protocol.Location]bool),
		out: &SemadexTemplates{Files: make(map[protocol.DocumentURI]bool), Problems: make(map[protocol.DocumentURI][]*cache.Diagnostic)},
	}
	var ids []metadata.PackageID
	for _, mp := range widest {
		if mp.DepsByImpPath[textTemplate] != "" || mp.DepsByImpPath[htmlTemplate] != "" {
			ids = append(ids, mp.ID)
		}
	}
	if len(ids) == 0 {
		return a.out, nil
	}
	view := snapshot.View().ID()
	templateMemo.Lock()
	defer templateMemo.Unlock()
	if templateMemo.of == nil {
		templateMemo.of, templateMemo.key = make(map[string]*SemadexTemplates), make(map[string]string)
	}
	key := func(ids []metadata.PackageID, files map[protocol.DocumentURI]bool) (string, error) {
		k, err := snapshot.SemadexKey(ctx, ids)
		if err != nil {
			return "", err
		}
		for _, f := range slices.Sorted(maps.Keys(files)) {
			h := "none"
			if fh, err := snapshot.ReadFile(ctx, f); err == nil {
				h = fh.Identity().Hash.String()
			}
			k += string(f) + h
		}
		return k, nil
	}
	// Which packages matter depends on all that import templates, or a package that has a function
	// that executes one. Those import one of the first, so the keys of all cover it.
	callers := func(of map[metadata.PackagePath]bool) (more []metadata.PackageID) {
		for _, mp := range widest {
			if a.loaded[mp.PkgPath] == nil {
				for _, id := range mp.DepsByPkgPath {
					if d := snapshot.Metadata(id); d != nil && of[d.PkgPath] {
						more = append(more, mp.ID)
						break
					}
				}
			}
		}
		return more
	}
	all := slices.Clone(ids)
	direct := make(map[metadata.PackagePath]bool)
	for _, id := range ids {
		direct[snapshot.Metadata(id).PkgPath] = true
	}
	all = append(all, callers(direct)...)
	slices.Sort(all)
	all = slices.Compact(all)
	if old := templateMemo.of[view]; old != nil {
		if k, err := key(all, old.asked()); err != nil {
			return nil, err
		} else if k == templateMemo.key[view] {
			return old, nil
		}
	}

	if err := a.load(ids); err != nil {
		return nil, err
	}
	for range 4 {
		of := a.wrappers()
		if len(of) == 0 {
			break
		}
		more := callers(of)
		if len(more) == 0 {
			break
		}
		if err := a.load(more); err != nil {
			return nil, err
		}
	}
	a.execute()
	a.report()
	k, err := key(all, a.out.asked())
	if err != nil {
		return nil, err
	}
	templateMemo.of[view], templateMemo.key[view] = a.out, k
	return a.out, ctx.Err()
}

func (t *SemadexTemplates) asked() map[protocol.DocumentURI]bool { return t.Files }

// At returns the uses at a place.
func (t *SemadexTemplates) At(uri protocol.DocumentURI, rng protocol.Range) (out []SemadexTemplateUse) {
	for _, u := range t.Uses {
		if u.Loc.URI == uri && protocol.ComparePosition(u.Loc.Range.Start, rng.Start) <= 0 && protocol.ComparePosition(rng.End, u.Loc.Range.End) <= 0 {
			out = append(out, u)
		}
	}
	return out
}

// Of returns the places in templates that use one of these declarations.
func (t *SemadexTemplates) Of(decls []protocol.Location) (out []protocol.Location) {
	for _, u := range t.Uses {
		if slices.Contains(decls, u.Decl) && !slices.Contains(out, u.Loc) {
			out = append(out, u.Loc)
		}
	}
	return out
}

// SemadexDeclarations returns where what is named at a place is declared, related methods included.
func SemadexDeclarations(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) (out []protocol.Location, err error) {
	refs, err := references(ctx, snapshot, fh, rng, true)
	for _, r := range refs {
		if r.isDeclaration {
			out = append(out, r.location)
		}
	}
	return out, err
}

// inTemplate returns an error if a template uses one of the declarations.
func (c *changeSet) inTemplate(what string, decls ...protocol.Location) error {
	t, err := SemadexTemplatesOf(c.ctx, c.snapshot)
	if err != nil {
		return err
	}
	if uses := t.Of(decls); len(uses) > 0 {
		return fmt.Errorf("%s at %s:%d", what, c.show(uses[0].URI), uses[0].Range.Start.Line+1)
	}
	return nil
}

// Family returns every place that names a template that is named at one of the places. A template
// that several files define, such as "content", is one: a layout uses them all. The place of one
// that is named by its file, or by New, is the empty range at its start.
func (t *SemadexTemplates) Family(at []SemadexTemplateUse) (out []protocol.Location) {
	in := make(map[protocol.Location]bool)
	for _, u := range at {
		if u.Template {
			in[u.Loc], in[u.Decl] = true, true
		}
	}
	for grew := true; grew; {
		grew = false
		for _, u := range t.Uses {
			if u.Template && in[u.Loc] != in[u.Decl] {
				in[u.Loc], in[u.Decl], grew = true, true, true
			}
		}
	}
	for loc := range in {
		out = append(out, loc)
	}
	slices.SortFunc(out, protocol.CompareLocation)
	return out
}

type (
	expression struct {
		pkg *cache.Package
		e   ast.Expr
		i   int // which result, if it is a call with several
	}
	call struct {
		pkg  *cache.Package
		call *ast.CallExpr
	}
	// An execution is a call of Execute or ExecuteTemplate, with what its arguments stand for when
	// it is seen from one of the callers of the function around it.
	execution struct {
		set, name, data expression            // name is empty for Execute
		bound           map[string]expression // what the parameters of the functions around it are
		test            bool                  // whether it may fail on purpose
		works           bool                  // whether the test says that it must not fail
		mixed           bool                  // whether another text may be the one that gets the data
	}
	templates struct {
		ctx        context.Context
		snapshot   *cache.Snapshot
		loaded     map[metadata.PackagePath]*cache.Package
		structs    map[string]expression   // the literal that a variable always holds, or none
		values     map[string][]expression // what is assigned to a variable, field or result, by place
		changes    map[string][]expression // calls that add to a template in a variable
		calls      map[string][]call       // of a function, by place
		executions []execution
		contents   map[protocol.DocumentURI]*protocol.Mapper
		seen       map[SemadexTemplateUse]bool
		found      map[found]*outcome
		order      []found
		visited    map[string]bool
		busy       map[ast.Expr]bool
		names      map[string][]string           // files of the workspace by name
		open       map[metadata.PackagePath]bool // packages whose callers matter
		bound      map[string]expression         // the parameters of the execution at hand
		unbound    *types.Func                   // a function whose parameter was needed and not bound
		seenFrom   *cache.Package                // the package it was seen from
		good       map[protocol.Location]bool    // where a name was right, for some data
		out        *SemadexTemplates
	}
)

func (a *templates) load(ids []metadata.PackageID) error {
	pkgs, err := a.snapshot.TypeCheck(a.ctx, ids...)
	if err != nil {
		return err
	}
	for _, pkg := range pkgs {
		path := pkg.Metadata().PkgPath
		if a.loaded[path] == nil {
			a.loaded[path] = pkg
			a.collect(pkg)
		}
	}
	return nil
}

// at identifies an object by its place, which is the same seen from every package.
func (a *templates) at(pkg *cache.Package, o types.Object) string {
	if o == nil || !o.Pos().IsValid() {
		return ""
	}
	p := pkg.FileSet().Position(o.Pos())
	return p.Filename + ":" + strconv.Itoa(p.Offset)
}

func isTemplate(t types.Type) bool {
	if p, ok := types.Unalias(t).(*types.Pointer); ok {
		t = p.Elem()
	}
	n, ok := types.Unalias(t).(*types.Named)
	return ok && n.Obj().Name() == "Template" && n.Obj().Pkg() != nil && isTemplatePackage(n.Obj().Pkg())
}

func isTemplatePackage(p *types.Package) bool {
	return p.Path() == textTemplate || p.Path() == htmlTemplate
}

// interesting tells which values are followed: templates, their functions, names and data.
func interesting(t types.Type) bool {
	if t == nil {
		return false
	}
	if isTemplate(t) || types.IsInterface(t) {
		return true
	}
	switch u := t.Underlying().(type) {
	case *types.Map:
		return true
	case *types.Basic:
		return u.Info()&types.IsString != 0
	case *types.Slice:
		b, ok := u.Elem().Underlying().(*types.Basic) // names of files, or bytes
		return ok && (b.Info()&types.IsString != 0 || b.Kind() == types.Byte)
	}
	return false
}

func object(info *types.Info, e ast.Expr) types.Object {
	switch e := ast.Unparen(e).(type) {
	case *ast.Ident:
		return info.ObjectOf(e)
	case *ast.SelectorExpr:
		return info.ObjectOf(e.Sel)
	case *ast.StarExpr:
		return object(info, e.X)
	case *ast.UnaryExpr:
		if e.Op == token.AND {
			return object(info, e.X)
		}
	case *ast.IndexExpr:
		return object(info, e.X)
	}
	return nil
}

// templateCall returns the name of a function or method of the template packages.
func templateCall(info *types.Info, c *ast.CallExpr) (name string, receiver ast.Expr) {
	s, ok := ast.Unparen(c.Fun).(*ast.SelectorExpr)
	if !ok {
		return "", nil
	}
	f, ok := info.Uses[s.Sel].(*types.Func)
	if !ok || f.Pkg() == nil || !isTemplatePackage(f.Pkg()) {
		return "", nil
	}
	if f.Signature().Recv() != nil {
		return f.Name(), s.X
	}
	return f.Name(), nil
}

func (a *templates) collect(pkg *cache.Package) {
	info := pkg.TypesInfo()
	assign := func(o types.Object, e ast.Expr, i int) {
		if v, ok := o.(*types.Var); ok && !v.IsField() {
			// The struct that a variable holds, if it never holds another.
			x := expression{pkg: pkg}
			k := a.at(pkg, o)
			if _, again := a.structs[k]; !again {
				if l := structLiteral(e); l != nil {
					x.e = l
				}
			}
			a.structs[k] = x
		}
		if o != nil && interesting(o.Type()) {
			if k := a.at(pkg, o); k != "" {
				a.values[k] = append(a.values[k], expression{pkg, e, i})
			}
		}
	}
	for _, pgf := range pkg.CompiledGoFiles() {
		test := isTest(pgf.URI)
		var functions []ast.Node
		var visit func(n ast.Node) bool
		visit = func(n ast.Node) bool {
			switch n := n.(type) {
			case *ast.FuncDecl, *ast.FuncLit:
				functions = append(functions, n)
				if d, ok := n.(*ast.FuncDecl); ok && d.Body != nil {
					ast.Inspect(d.Body, visit)
				} else if l, ok := n.(*ast.FuncLit); ok {
					ast.Inspect(l.Body, visit)
				}
				functions = functions[:len(functions)-1]
				return false
			case *ast.AssignStmt:
				for i, l := range n.Lhs {
					if len(n.Lhs) == len(n.Rhs) {
						assign(object(info, l), n.Rhs[i], 0)
					} else {
						assign(object(info, l), n.Rhs[0], i)
					}
				}
			case *ast.ValueSpec:
				for i, l := range n.Names {
					if len(n.Names) == len(n.Values) {
						assign(info.Defs[l], n.Values[i], 0)
					} else if len(n.Values) == 1 {
						assign(info.Defs[l], n.Values[0], i)
					}
				}
			case *ast.CompositeLit:
				s, ok := derefUnder(info.TypeOf(n)).(*types.Struct)
				if !ok {
					return true
				}
				for i, e := range n.Elts {
					if kv, ok := e.(*ast.KeyValueExpr); ok {
						if id, ok := kv.Key.(*ast.Ident); ok {
							assign(info.Uses[id], kv.Value, 0)
						}
					} else if i < s.NumFields() {
						assign(s.Field(i), e, 0)
					}
				}
			case *ast.ReturnStmt:
				if len(functions) == 0 || len(n.Results) == 0 {
					return true
				}
				if d, ok := functions[len(functions)-1].(*ast.FuncDecl); ok {
					f, _ := info.Defs[d.Name].(*types.Func)
					if f == nil {
						return true
					}
					rs := f.Signature().Results()
					for i := range rs.Len() {
						if !interesting(rs.At(i).Type()) {
							continue
						}
						k := a.at(pkg, f) + "#" + strconv.Itoa(i)
						if len(n.Results) == rs.Len() {
							a.values[k] = append(a.values[k], expression{pkg, n.Results[i], 0})
						} else {
							a.values[k] = append(a.values[k], expression{pkg, n.Results[0], i})
						}
					}
				}
			case *ast.CallExpr:
				name, receiver := templateCall(info, n)
				switch name {
				case "":
					if f, ok := object(info, n.Fun).(*types.Func); ok {
						k := a.at(pkg, f)
						a.calls[k] = append(a.calls[k], call{pkg, n})
					}
				case "Execute":
					if len(n.Args) == 2 {
						a.executions = append(a.executions, execution{set: expression{pkg, receiver, 0}, data: expression{pkg, n.Args[1], 0}, test: test && !works(pgf, n), works: test && works(pgf, n)})
					}
				case "ExecuteTemplate":
					if len(n.Args) == 3 {
						a.executions = append(a.executions, execution{set: expression{pkg, receiver, 0}, name: expression{pkg, n.Args[1], 0}, data: expression{pkg, n.Args[2], 0}, test: test && !works(pgf, n), works: test && works(pgf, n)})
					}
				case "Parse", "ParseFiles", "ParseGlob", "ParseFS", "Funcs", "Delims", "AddParseTree":
					// t.New("a").Parse(text) changes t.
					root := receiver
					for root != nil {
						c, ok := ast.Unparen(root).(*ast.CallExpr)
						if !ok {
							break
						}
						_, root = templateCall(info, c)
					}
					if root != nil {
						if k := a.at(pkg, object(info, root)); k != "" {
							a.changes[k] = append(a.changes[k], expression{pkg, n, 0})
						}
					}
				}
			}
			return true
		}
		ast.Inspect(pgf.File, visit)
	}
}

func derefUnder(t types.Type) types.Type {
	if t == nil {
		return nil
	}
	if p, ok := t.Underlying().(*types.Pointer); ok {
		t = p.Elem()
	}
	return t.Underlying()
}

// parameter returns which parameter of which function an expression is, -1 for the receiver.
func parameter(x expression) (*types.Func, int, bool) {
	if x.e == nil {
		return nil, 0, false
	}
	v, ok := object(x.pkg.TypesInfo(), x.e).(*types.Var)
	if !ok || v.IsField() {
		return nil, 0, false
	}
	if e := ast.Unparen(x.e); is[*ast.UnaryExpr](e) || is[*ast.StarExpr](e) {
		if n, ok := types.Unalias(v.Type()).(*types.Named); !ok || n.Obj().Name() != "Template" {
			return nil, 0, false // a pointer to it, or what it points to, is another value
		}
	}
	pgf, err := x.pkg.FileEnclosing(x.e.Pos())
	if err != nil {
		return nil, 0, false
	}
	for _, d := range pgf.File.Decls {
		if d, ok := d.(*ast.FuncDecl); ok && d.Pos() <= x.e.Pos() && x.e.Pos() < d.End() {
			f, _ := x.pkg.TypesInfo().Defs[d.Name].(*types.Func)
			if f == nil {
				return nil, 0, false
			}
			if f.Signature().Recv() == v {
				return f, -1, true
			}
			for i := range f.Signature().Params().Len() {
				if f.Signature().Params().At(i) == v {
					return f, i, !(f.Signature().Variadic() && i == f.Signature().Params().Len()-1)
				}
			}
		}
	}
	return nil, 0, false
}

// enclosing returns the function that an expression is in.
func enclosing(x expression) *types.Func {
	if x.e == nil {
		return nil
	}
	pgf, err := x.pkg.FileEnclosing(x.e.Pos())
	if err != nil {
		return nil
	}
	for _, d := range pgf.File.Decls {
		if d, ok := d.(*ast.FuncDecl); ok && d.Pos() <= x.e.Pos() && x.e.Pos() < d.End() {
			f, _ := x.pkg.TypesInfo().Defs[d.Name].(*types.Func)
			return f
		}
	}
	return nil
}

// wrappers returns the packages with functions that execute a template with their parameters, or
// that take one.
func (a *templates) wrappers() map[metadata.PackagePath]bool {
	of := a.open
	for _, x := range a.expand() {
		a.bound = x.bound
		a.set(x.set)
		a.bound = nil
		for _, e := range []expression{x.name, x.data, x.set} {
			if f, _, ok := parameter(e); ok && f.Exported() {
				of[e.pkg.Metadata().PkgPath] = true
			}
		}
	}
	return of
}

// expand looks at executions from the callers of the functions they are in, as far as the
// parameters of those matter.
func (a *templates) expand() (out []execution) {
	var expand func(x execution, depth int)
	expand = func(x execution, depth int) {
		var f *types.Func
		pkg := x.data.pkg
		for _, e := range []expression{x.data, x.name, x.set} {
			if g, _, ok := parameter(e); ok {
				f, pkg = g, e.pkg
				break
			}
		}
		if f == nil {
			// The text may be a parameter.
			a.bound, a.unbound = x.bound, nil
			a.set(x.set)
			if f = a.unbound; f != nil {
				pkg = a.seenFrom
				// Of several texts for a function that only makes the template, the one executed isn't known.
				if len(a.calls[a.at(pkg, f)]) > 1 && enclosing(x.set) != f {
					x.works, x.mixed = false, true
				}
			}
			a.bound = nil
		}
		if f == nil || depth == 6 || len(out) > 5000 {
			out = append(out, x)
			return
		}
		calls := a.calls[a.at(pkg, f)]
		if len(calls) == 0 {
			out = append(out, x)
			return
		}
		for _, c := range calls {
			y := x
			y.bound = maps.Clone(x.bound)
			if y.bound == nil {
				y.bound = make(map[string]expression)
			}
			for i := range f.Signature().Params().Len() {
				if i < len(c.call.Args) && !(f.Signature().Variadic() && i == f.Signature().Params().Len()-1) {
					y.bound[a.at(pkg, f.Signature().Params().At(i))] = expression{c.pkg, c.call.Args[i], 0}
				}
			}
			info := c.pkg.TypesInfo()
			for _, e := range []*expression{&y.data, &y.name, &y.set} {
				g, i, ok := parameter(*e)
				if !ok || g != f {
					continue
				}
				if s, isMethod := ast.Unparen(c.call.Fun).(*ast.SelectorExpr); i < 0 && isMethod {
					want, have := f.Signature().Recv().Type(), info.TypeOf(s.X)
					if e == &y.data && is[*types.Pointer](types.Unalias(want)) && have != nil && !is[*types.Pointer](have.Underlying()) {
						continue // the call takes the address
					}
					*e = expression{c.pkg, s.X, 0}
				} else if i >= 0 && i < len(c.call.Args) && info.Types[c.call.Args[i]].Type != nil {
					*e = expression{c.pkg, c.call.Args[i], 0}
				}
			}
			if pgf, err := c.pkg.FileEnclosing(c.call.Pos()); err == nil && isTest(pgf.URI) {
				y.works = y.works || works(pgf, c.call)
				y.test = !y.works
			}
			expand(y, depth+1)
		}
	}
	for _, x := range a.executions {
		expand(x, 0)
	}
	return out
}

// -- which templates a value holds --

type (
	// A source is the text of templates.
	source struct {
		name string // of the template with the text that is not in a definition
		uri  protocol.DocumentURI
		text string
		pkg  *cache.Package // for text in Go code
		pgf  *parsego.File
		lits []literal
	}
	literal struct {
		start int // where its value starts in the text
		lit   *ast.BasicLit
	}
	templateSet struct {
		sources     []source
		funcs       map[string]expression
		allFuncs    bool // whether no function is missing
		complete    bool // whether no template is missing
		mixed       bool // whether these are several sets, one of which is used at a time
		several     bool // whether not all texts may be parsed
		left, right string
		current     map[string]expression // names of the template itself, with where they are written
	}
)

func (s *templateSet) add(o *templateSet) {
	for _, src := range o.sources {
		if !slices.ContainsFunc(s.sources, func(t source) bool {
			return t.uri == src.uri && t.name == src.name && (src.pgf == nil || len(src.lits) == len(t.lits) && len(src.lits) > 0 && src.lits[0] == t.lits[0])
		}) {
			s.sources = append(s.sources, src)
		}
	}
	for n, f := range o.funcs {
		s.funcs[n] = f
	}
	s.allFuncs = s.allFuncs && o.allFuncs
	s.complete = s.complete && o.complete
	s.mixed = s.mixed || o.mixed
	s.several = s.several || o.several
	if o.left != "" {
		s.left = o.left
	}
	if o.right != "" {
		s.right = o.right
	}
}

func newSet() *templateSet {
	return &templateSet{funcs: make(map[string]expression), allFuncs: true, complete: true, current: make(map[string]expression)}
}

func (a *templates) set(x expression) *templateSet {
	s := newSet()
	if x.e == nil {
		s.allFuncs, s.complete = false, false
		return s
	}
	info := x.pkg.TypesInfo()
	unknown := func() *templateSet {
		s.allFuncs, s.complete = false, false
		return s
	}
	e := ast.Unparen(x.e)
	if c, ok := e.(*ast.CallExpr); ok {
		name, receiver := templateCall(info, c)
		if name != "" && receiver != nil {
			s = a.set(expression{x.pkg, receiver, 0})
		}
		arg := func(i int) expression {
			if i < len(c.Args) {
				return expression{x.pkg, c.Args[i], 0}
			}
			return expression{}
		}
		switch name {
		case "":
			f, ok := object(info, c.Fun).(*types.Func)
			if !ok {
				return unknown()
			}
			// What it makes of its parameters is up to this call.
			defer a.bind(x.pkg, f, c)()
			return a.union(a.at(x.pkg, f)+"#"+strconv.Itoa(x.i), s)
		case "Must":
			return a.set(arg(0))
		case "New", "Lookup":
			s.current = make(map[string]expression)
			for _, o := range a.options(arg(0)) {
				if n, ok := a.text(o); ok {
					s.current[n] = o
				} else {
					s.complete = false
				}
			}
		case "Clone", "Option":
		case "Funcs":
			a.functions(arg(0), s)
		case "Delims":
			l, ok1 := a.text(arg(0))
			r, ok2 := a.text(arg(1))
			if !ok1 || !ok2 {
				return unknown()
			}
			s.left, s.right = l, r
		case "Parse":
			texts := a.options(arg(0))
			s.several = s.several || len(texts) > 1
			for _, o := range texts {
				src, ok := a.source(o)
				if !ok {
					s.complete = false
					continue
				}
				names := s.current
				if len(names) == 0 {
					names = map[string]expression{"": {}}
				}
				for n := range names {
					src.name = n
					s.sources = append(s.sources, src)
				}
			}
		case "ParseFiles", "ParseGlob", "ParseFS":
			var files []string
			dirs := a.from(x.pkg, c.Pos())
			args := c.Args
			var paths []expression
			if name == "ParseFS" && len(args) > 0 {
				d, ok := a.filesystem(arg(0), dirs)
				if !ok {
					s.complete = false
					break
				}
				dirs, args = d, args[1:]
			}
			for i, e := range args {
				os := a.options(expression{x.pkg, e, 0})
				if !c.Ellipsis.IsValid() || i < len(args)-1 {
					paths = append(paths, os...)
					continue
				}
				for _, o := range os {
					lit, ok := ast.Unparen(o.e).(*ast.CompositeLit)
					if !ok {
						s.complete = false
						continue
					}
					for _, e := range lit.Elts {
						paths = append(paths, a.options(expression{o.pkg, e, 0})...)
					}
				}
			}
			for _, e := range paths {
				p, exact := a.pattern(e)
				if !exact && strings.Trim(p, "*/.") == "" {
					s.complete = false
					continue
				}
				s.mixed = s.mixed || !exact
				found := a.find(dirs, p, name != "ParseFiles" || !exact)
				if len(found) == 0 {
					s.complete = false
				}
				files = append(files, found...)
			}
			for i, f := range files {
				uri := protocol.URIFromPath(f)
				m := a.mapper(uri)
				if m == nil {
					s.complete = false
					continue
				}
				s.sources = append(s.sources, source{name: filepath.Base(f), uri: uri, text: string(m.Content)})
				if receiver == nil && i == 0 {
					s.current = map[string]expression{filepath.Base(f): {}}
				}
			}
		default:
			return unknown()
		}
		return s
	}
	o := object(info, e)
	if _, ok := o.(*types.Var); !ok {
		return unknown()
	}
	s = a.union(a.at(x.pkg, o), s)
	s.mixed = s.mixed || is[*ast.IndexExpr](e)
	return s
}

// bind gives the parameters of a function the values of a call, until the returned function is called.
func (a *templates) bind(pkg *cache.Package, f *types.Func, c *ast.CallExpr) func() {
	old := a.bound
	a.bound = maps.Clone(old)
	if a.bound == nil {
		a.bound = make(map[string]expression)
	}
	sig := f.Signature()
	for i := range sig.Params().Len() {
		if i < len(c.Args) && !(sig.Variadic() && i == sig.Params().Len()-1) {
			a.bound[a.at(pkg, sig.Params().At(i))] = expression{pkg, c.Args[i], 0}
		}
	}
	return func() { a.bound = old }
}

// union returns what all values and changes of a variable give together.
func (a *templates) union(k string, s *templateSet) *templateSet {
	if a.visited[k] {
		return s // nothing more
	}
	a.visited[k] = true
	defer delete(a.visited, k)
	known, with := false, 0
	for i, xs := range [][]expression{a.values[k], a.changes[k]} {
		for _, x := range xs {
			if id, ok := ast.Unparen(x.e).(*ast.Ident); ok && id.Name == "nil" {
				continue
			}
			o := a.set(x)
			s.add(o)
			if i == 0 {
				known = true
				if len(o.sources) > 0 {
					with++
				}
				for n, x := range o.current {
					s.current[n] = x
				}
			}
		}
	}
	if !known {
		s.allFuncs, s.complete = false, false
	}
	s.several = s.several || with > 1
	return s
}

func (a *templates) functions(x expression, s *templateSet) {
	if x.e == nil {
		s.allFuncs = false
		return
	}
	e := ast.Unparen(x.e)
	info := x.pkg.TypesInfo()
	switch e := e.(type) {
	case *ast.CompositeLit:
		for _, el := range e.Elts {
			kv, ok := el.(*ast.KeyValueExpr)
			if !ok {
				s.allFuncs = false
				continue
			}
			if n, ok := a.text(expression{x.pkg, kv.Key, 0}); ok {
				s.funcs[n] = expression{x.pkg, kv.Value, 0}
			} else {
				s.allFuncs = false
			}
		}
		return
	case *ast.CallExpr:
		if tv := info.Types[e.Fun]; tv.IsType() && len(e.Args) == 1 {
			a.functions(expression{x.pkg, e.Args[0], 0}, s)
			return
		}
		if f, ok := object(info, e.Fun).(*types.Func); ok {
			a.functionsOf(a.at(x.pkg, f)+"#0", s)
			return
		}
	case *ast.Ident, *ast.SelectorExpr:
		if v, ok := object(info, e).(*types.Var); ok {
			a.functionsOf(a.at(x.pkg, v), s)
			return
		}
	}
	s.allFuncs = false
}

func (a *templates) functionsOf(k string, s *templateSet) {
	if len(a.values[k]) == 0 || a.visited[k] {
		s.allFuncs = false
		return
	}
	a.visited[k] = true
	defer delete(a.visited, k)
	for _, x := range a.values[k] {
		if types.IsInterface(x.pkg.TypesInfo().TypeOf(x.e)) || derefUnder(x.pkg.TypesInfo().TypeOf(x.e)) == nil {
			s.allFuncs = false
			continue
		}
		// m["name"] = f gives a function; it is found by its key only in a literal.
		if _, ok := derefUnder(x.pkg.TypesInfo().TypeOf(x.e)).(*types.Map); !ok {
			s.allFuncs = false
			continue
		}
		a.functions(x, s)
	}
}

func structLiteral(e ast.Expr) *ast.CompositeLit {
	e = ast.Unparen(e)
	if u, ok := e.(*ast.UnaryExpr); ok && u.Op == token.AND {
		e = ast.Unparen(u.X)
	}
	l, _ := e.(*ast.CompositeLit)
	return l
}

// fieldOf returns what a literal gives a field by its name.
func fieldOf(l *ast.CompositeLit, name string) ast.Expr {
	for _, e := range l.Elts {
		if kv, ok := e.(*ast.KeyValueExpr); ok {
			if id, ok := kv.Key.(*ast.Ident); ok && id.Name == name {
				return kv.Value
			}
		}
	}
	return nil
}

// options returns the expressions that a text can come from: it follows variables, parameters,
// results and conversions.
func (a *templates) options(x expression) []expression {
	if x.e == nil {
		return []expression{x}
	}
	info := x.pkg.TypesInfo()
	e := ast.Unparen(x.e)
	x.e = e
	if info.Types[e].Value != nil {
		return []expression{x}
	}
	var from []expression
	key := ""
	switch e := e.(type) {
	case *ast.CallExpr:
		if info.Types[e.Fun].IsType() && len(e.Args) == 1 {
			return a.options(expression{x.pkg, e.Args[0], 0})
		}
		if f, ok := object(info, e.Fun).(*types.Func); ok {
			key = a.at(x.pkg, f) + "#" + strconv.Itoa(x.i)
			from = a.values[key]
		}
	case *ast.Ident, *ast.SelectorExpr:
		v, ok := object(info, e).(*types.Var)
		if !ok {
			break
		}
		key = a.at(x.pkg, v)
		if s, ok := e.(*ast.SelectorExpr); ok && v.IsField() {
			if h := a.structs[a.at(x.pkg, object(info, s.X))]; h.e != nil {
				if value := fieldOf(h.e.(*ast.CompositeLit), v.Name()); value != nil {
					return a.options(expression{h.pkg, value, 0})
				}
			}
		}
		if b, ok := a.bound[key]; ok {
			from = []expression{b}
			break
		}
		if f, i, ok := parameter(x); ok && i >= 0 {
			if a.unbound == nil {
				a.unbound, a.seenFrom = f, x.pkg
			}
			if f.Exported() {
				a.open[x.pkg.Metadata().PkgPath] = true
			}
			for _, c := range a.calls[a.at(x.pkg, f)] {
				if i < len(c.call.Args) {
					from = append(from, expression{c.pkg, c.call.Args[i], 0})
				}
			}
		}
		from = append(from, a.values[key]...)
	}
	if len(from) == 0 || a.visited[key] {
		return []expression{x}
	}
	a.visited[key] = true
	defer delete(a.visited, key)
	var out []expression
	for _, y := range from {
		for _, o := range a.options(y) {
			if !slices.Contains(out, o) {
				out = append(out, o)
			}
		}
	}
	return out
}

// pattern returns a path, with * for what is not known.
func (a *templates) pattern(x expression) (p string, exact bool) {
	if v, ok := a.text(x); ok {
		return v, true
	}
	switch e := ast.Unparen(x.e).(type) {
	case *ast.BinaryExpr:
		l, ok1 := a.pattern(expression{x.pkg, e.X, 0})
		r, ok2 := a.pattern(expression{x.pkg, e.Y, 0})
		return l + r, ok1 && ok2
	case *ast.CallExpr:
		if isJoin(x.pkg.TypesInfo(), e) {
			var parts []string
			for _, arg := range e.Args {
				p, _ := a.pattern(expression{x.pkg, arg, 0})
				parts = append(parts, p)
			}
			// A folder that isn't known is one that the program starts in, or above.
			return strings.TrimPrefix(pathpkg.Join(parts...), "*/"), false
		}
	}
	return "*", false
}

func isJoin(info *types.Info, c *ast.CallExpr) bool {
	f, ok := object(info, c.Fun).(*types.Func)
	return ok && (f.FullName() == "path/filepath.Join" || f.FullName() == "path.Join")
}

// text returns the value of a text that is constant, or a path joined from constants.
func (a *templates) text(x expression) (string, bool) {
	if x.e == nil {
		return "", false
	}
	os := a.options(x)
	if len(os) != 1 {
		return "", false
	}
	x = os[0]
	info := x.pkg.TypesInfo()
	if v := info.Types[x.e].Value; v != nil && v.Kind() == constant.String {
		return constant.StringVal(v), true
	}
	c, ok := x.e.(*ast.CallExpr)
	if !ok || !isJoin(info, c) || a.busy[c] {
		return "", false
	}
	a.busy[c] = true // dir = filepath.Join(dir, "x") starts from itself
	defer delete(a.busy, c)
	var parts []string
	for _, e := range c.Args {
		p, ok := a.text(expression{x.pkg, e, 0})
		if !ok {
			return "", false
		}
		parts = append(parts, p)
	}
	return pathpkg.Join(parts...), true
}

// from returns the folders that a relative path may start from: a program is usually started in
// the folder of its package, or further up.
func (a *templates) from(pkg *cache.Package, pos token.Pos) (dirs []string) {
	root := a.snapshot.View().Root().Path()
	dir := filepath.Dir(pkg.FileSet().Position(pos).Filename)
	for {
		dirs = append(dirs, dir)
		if up := filepath.Dir(dir); dir == root || up == dir || !strings.HasPrefix(dir, root) {
			return dirs
		}
		dir = filepath.Dir(dir)
	}
}

// find returns the files that a path or pattern stands for in the first folder that has some. If the
// path may start in several folders and none has them, a file further away will do, if it is the only
// one with such a path.
func (a *templates) find(dirs []string, p string, pattern bool) []string {
	found := findIn(dirs, p, pattern)
	root := a.snapshot.View().Root().Path()
	if len(found) > 0 || pattern || len(dirs) == 0 || dirs[len(dirs)-1] != root || filepath.IsAbs(p) || strings.Contains(p, "..") {
		return found
	}
	if a.names == nil {
		a.names = make(map[string][]string)
		filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
			if err != nil {
				return nil
			}
			if name := d.Name(); d.IsDir() {
				if path != root && (name == "node_modules" || name == "vendor" || strings.HasPrefix(name, ".")) {
					return fs.SkipDir
				}
			} else if d.Type().IsRegular() {
				a.names[name] = append(a.names[name], path)
			}
			return nil
		})
	}
	suffix := string(filepath.Separator) + filepath.Clean(filepath.FromSlash(p))
	for _, path := range a.names[filepath.Base(p)] {
		if strings.HasSuffix(path, suffix) {
			found = append(found, path)
		}
	}
	if len(found) != 1 {
		return nil
	}
	return found
}

func findIn(dirs []string, p string, pattern bool) []string {
	p = filepath.FromSlash(p)
	if filepath.IsAbs(p) {
		dirs = []string{""}
	}
	for _, d := range dirs {
		full := filepath.Join(d, p)
		if filepath.IsAbs(p) {
			full = p
		}
		if !pattern {
			if i, err := os.Stat(full); err == nil && i.Mode().IsRegular() {
				return []string{full}
			}
			continue
		}
		found, _ := filepath.Glob(full)
		found = slices.DeleteFunc(found, func(f string) bool {
			i, err := os.Stat(f)
			return err != nil || !i.Mode().IsRegular()
		})
		if len(found) > 0 {
			return found
		}
	}
	return nil
}

// filesystem returns the folder that an fs.FS shows.
func (a *templates) filesystem(x expression, dirs []string) ([]string, bool) {
	info := x.pkg.TypesInfo()
	e := ast.Unparen(x.e)
	if a.busy[e] {
		return nil, false
	}
	a.busy[e] = true
	defer delete(a.busy, e)
	if c, ok := e.(*ast.CallExpr); ok {
		f, _ := object(info, c.Fun).(*types.Func)
		if f == nil || f.Pkg() == nil {
			return nil, false
		}
		switch f.FullName() {
		case "os.DirFS":
			p, ok := a.text(expression{x.pkg, c.Args[0], 0})
			if !ok {
				return nil, false
			}
			for _, d := range dirs {
				if i, err := os.Stat(filepath.Join(d, filepath.FromSlash(p))); err == nil && i.IsDir() && !filepath.IsAbs(p) {
					return []string{filepath.Join(d, filepath.FromSlash(p))}, true
				}
			}
		case "io/fs.Sub":
			if len(c.Args) == 2 {
				in, ok := a.filesystem(expression{x.pkg, c.Args[0], 0}, dirs)
				p, ok2 := a.text(expression{x.pkg, c.Args[1], 0})
				if ok && ok2 && len(in) == 1 {
					return []string{filepath.Join(in[0], filepath.FromSlash(p))}, true
				}
			}
		default:
			if v := a.values[a.at(x.pkg, f)+"#"+strconv.Itoa(x.i)]; len(v) == 1 {
				return a.filesystem(v[0], a.from(v[0].pkg, v[0].e.Pos()))
			}
		}
		return nil, false
	}
	v, ok := object(info, e).(*types.Var)
	if !ok {
		return nil, false
	}
	if n, ok := types.Unalias(v.Type()).(*types.Named); ok && n.Obj().Name() == "FS" && n.Obj().Pkg() != nil && n.Obj().Pkg().Path() == "embed" && v.Pos().IsValid() {
		return []string{filepath.Dir(x.pkg.FileSet().Position(v.Pos()).Filename)}, true
	}
	if vs := a.values[a.at(x.pkg, v)]; len(vs) == 1 && vs[0].e != x.e {
		return a.filesystem(vs[0], dirs)
	}
	return nil, false
}

func (a *templates) mapper(uri protocol.DocumentURI) *protocol.Mapper {
	if m, ok := a.contents[uri]; ok {
		return m
	}
	a.contents[uri] = nil
	if fh, err := a.snapshot.ReadFile(a.ctx, uri); err == nil {
		if b, err := fh.Content(); err == nil && utf8.Valid(b) {
			a.contents[uri] = protocol.NewMapper(uri, b)
			a.out.Files[uri] = true
		}
	}
	return a.contents[uri]
}

// source returns a text in Go code, with the literals it is made of.
func (a *templates) source(x expression) (source, bool) {
	text, ok := a.text(x)
	if !ok {
		file := func(paths []string) (source, bool) {
			if len(paths) != 1 {
				return source{}, false
			}
			uri := protocol.URIFromPath(paths[0])
			m := a.mapper(uri)
			if m == nil {
				return source{}, false
			}
			return source{uri: uri, text: string(m.Content)}, true
		}
		if c, ok := x.e.(*ast.CallExpr); ok {
			f, _ := object(x.pkg.TypesInfo(), c.Fun).(*types.Func)
			dirs := a.from(x.pkg, c.Pos())
			if f == nil || len(c.Args) == 0 {
				return source{}, false
			}
			switch f.FullName() {
			case "os.ReadFile", "io/ioutil.ReadFile":
			case "(embed.FS).ReadFile":
				if dirs, ok = a.filesystem(expression{x.pkg, ast.Unparen(c.Fun).(*ast.SelectorExpr).X, 0}, dirs); !ok {
					return source{}, false
				}
			default:
				return source{}, false
			}
			p, exact := a.pattern(expression{x.pkg, c.Args[0], 0})
			if strings.Contains(p, "*") && !exact {
				return source{}, false
			}
			return file(a.find(dirs, p, false))
		}
		// Text from an embedded file: //go:embed page.html, var page string
		if v, ok := object(x.pkg.TypesInfo(), x.e).(*types.Var); ok && !v.IsField() {
			if f := a.embedded(x.pkg, v); f != "" {
				return file([]string{f})
			}
		}
		return source{}, false
	}
	s := source{text: text}
	at := 0
	var walk func(pkg *cache.Package, e ast.Expr) bool
	walk = func(pkg *cache.Package, e ast.Expr) bool {
		switch e := ast.Unparen(e).(type) {
		case *ast.BasicLit:
			pgf, err := pkg.FileEnclosing(e.Pos())
			if err != nil || s.pgf != nil && s.pgf != pgf {
				return false
			}
			s.pkg, s.pgf, s.uri = pkg, pgf, pgf.URI
			s.lits = append(s.lits, literal{at, e})
			v, _ := strconv.Unquote(e.Value)
			at += len(v)
			return true
		case *ast.BinaryExpr:
			return walk(pkg, e.X) && walk(pkg, e.Y)
		case *ast.CallExpr:
			return len(e.Args) == 1 && walk(pkg, e.Args[0])
		case *ast.Ident, *ast.SelectorExpr:
			o := object(pkg.TypesInfo(), e)
			if o == nil {
				return false
			}
			if v := a.values[a.at(pkg, o)]; len(v) == 1 {
				return walk(v[0].pkg, v[0].e)
			}
		}
		return false
	}
	return s, walk(x.pkg, x.e) && at == len(text)
}

func (a *templates) embedded(pkg *cache.Package, v *types.Var) string {
	pgf, err := pkg.FileEnclosing(v.Pos())
	if err != nil {
		return ""
	}
	for _, d := range pgf.File.Decls {
		g, ok := d.(*ast.GenDecl)
		if !ok || g.Tok != token.VAR {
			continue
		}
		for _, s := range g.Specs {
			s := s.(*ast.ValueSpec)
			if len(s.Names) != 1 || pkg.TypesInfo().Defs[s.Names[0]] != v {
				continue
			}
			for _, doc := range []*ast.CommentGroup{g.Doc, s.Doc} {
				for _, l := range docs(doc) {
					if p, ok := strings.CutPrefix(l, "//go:embed "); ok {
						return filepath.Join(filepath.Dir(pgf.URI.Path()), filepath.FromSlash(strings.Trim(strings.TrimSpace(p), "\"`")))
					}
				}
			}
		}
	}
	return ""
}

// location maps a part of the text to the file it is in.
func (a *templates) location(s *source, start, end int) (protocol.Location, bool) {
	if s.pgf == nil {
		m := a.mapper(s.uri)
		if m == nil || end > len(s.text) {
			return protocol.Location{}, false
		}
		loc, err := m.OffsetLocation(start, end)
		return loc, err == nil
	}
	pos := func(n int, after bool) token.Pos {
		for i, l := range slices.Backward(s.lits) {
			if n > l.start || n == l.start && (!after || i == 0) {
				return inLiteral(l.lit, n-l.start)
			}
		}
		return token.NoPos
	}
	p, q := pos(start, false), pos(end, true)
	if !p.IsValid() || !q.IsValid() || q < p {
		return protocol.Location{}, false
	}
	loc, err := s.pgf.PosLocation(p, q)
	return loc, err == nil
}

// inLiteral returns the place of the n-th byte of a literal's value.
func inLiteral(l *ast.BasicLit, n int) token.Pos {
	in := l.Value[1 : len(l.Value)-1]
	at := 0
	for at < len(in) && n > 0 {
		if l.Value[0] == '`' {
			if in[at] != '\r' {
				n--
			}
			at++
			continue
		}
		c, multi, rest, err := strconv.UnquoteChar(in[at:], '"')
		if err != nil {
			return token.NoPos
		}
		if size := utf8.RuneLen(c); multi && size > 0 {
			n -= size
		} else {
			n--
		}
		at = len(in) - len(rest)
	}
	return l.ValuePos + 1 + token.Pos(at)
}

// -- executions --

type (
	found struct {
		loc     protocol.Location
		message string
	}
	outcome struct{ bad, maybe, mixed int } // maybe: in a branch; mixed: perhaps with data for another template
)

func (a *templates) problem(loc protocol.Location, format string, args ...any) *outcome {
	f := found{loc, fmt.Sprintf(format, args...)}
	if a.found[f] == nil {
		a.found[f] = new(outcome)
		a.order = append(a.order, f)
	}
	return a.found[f]
}

func (a *templates) report() {
	for _, f := range a.order {
		o := a.found[f]
		good := a.good[f.loc]
		if o.bad+o.maybe == 0 && good {
			continue
		}
		severity := protocol.SeverityError
		if o.bad == 0 && good {
			severity = protocol.SeverityWarning
		}
		a.out.Problems[f.loc.URI] = append(a.out.Problems[f.loc.URI], &cache.Diagnostic{
			URI: f.loc.URI, Range: f.loc.Range, Severity: severity, Source: cache.TemplateError, Message: f.message,
		})
	}
}

func (a *templates) use(u SemadexTemplateUse) {
	if !a.seen[u] {
		a.seen[u] = true
		a.out.Uses = append(a.out.Uses, u)
	}
}

type tree struct {
	*parse.Tree
	src *source
	def protocol.Location // its name in a definition, or the start of its file
}

func (a *templates) execute() {
	for _, x := range a.expand() {
		if a.ctx.Err() != nil {
			return
		}
		a.bound = x.bound
		s := a.set(x.set)
		trees := make(map[string][]*tree)
		broken := false
		for i := range s.sources {
			ts, ok := a.parse(&s.sources[i], s, x)
			broken = broken || !ok
			for _, t := range ts {
				trees[t.Name] = append(trees[t.Name], t)
			}
		}
		if broken {
			continue
		}
		names := s.current
		if x.name.e != nil {
			names = make(map[string]expression)
			if n, ok := a.text(x.name); ok {
				names[n] = x.name
			}
		}
		w := &walker{a: a, set: s, trees: trees, test: x.test, works: x.works, mixed: x.mixed, visited: make(map[string]bool)}
		for n, e := range names {
			for _, t := range trees[n] {
				if e.e != nil && x.name.e != nil {
					a.nameInGo(e, t)
				}
				w.run(t, a.data(x.data))
			}
			if len(trees[n]) == 0 && s.complete && len(s.sources) > 0 && x.name.e != nil && !x.test {
				if loc, ok := a.inGo(e); ok {
					a.problem(loc, "no template is named %q", n).bad++
				}
			}
		}
		// Templates that nothing calls still have names worth finding.
		for _, ts := range trees {
			for _, t := range ts {
				w.run(t, value{})
			}
		}
	}
}

func (a *templates) inGo(e expression) (protocol.Location, bool) {
	l, ok := ast.Unparen(e.e).(*ast.BasicLit)
	if !ok {
		if o := object(e.pkg.TypesInfo(), e.e); o != nil {
			if v := a.values[a.at(e.pkg, o)]; len(v) == 1 && is[*ast.BasicLit](ast.Unparen(v[0].e)) {
				return a.inGo(v[0])
			}
		}
		return protocol.Location{}, false
	}
	pgf, err := e.pkg.FileEnclosing(l.Pos())
	if err != nil {
		return protocol.Location{}, false
	}
	loc, err := pgf.PosLocation(l.Pos()+1, l.End()-1)
	return loc, err == nil
}

func (a *templates) nameInGo(e expression, t *tree) {
	if loc, ok := a.inGo(e); ok {
		a.use(SemadexTemplateUse{Loc: loc, Name: t.Name, Decl: t.def, Template: true})
	}
}

// parse returns the templates in a text, and reports an error in it.
func (a *templates) parse(src *source, s *templateSet, x execution) ([]*tree, bool) {
	left, right := s.left, s.right
	if left == "" {
		left = "{{"
	}
	if right == "" {
		right = "}}"
	}
	name := src.name
	p := parse.New(name)
	p.Mode = parse.SkipFuncCheck
	set := make(map[string]*parse.Tree)
	if _, err := p.Parse(src.text, left, right, set); err != nil {
		// If it is one of several texts, which one has to work is not known.
		if x.test || isTest(src.uri) && (!x.works || s.mixed || s.several) {
			return nil, false
		}
		// template: name:12: message
		message := strings.TrimPrefix(err.Error(), "template: "+name+":")
		number, rest, ok := strings.Cut(message, ": ")
		line, err := strconv.Atoi(strings.Split(number, ":")[0])
		if !ok || err != nil {
			return nil, false
		}
		start := 0
		for range line - 1 {
			start += strings.IndexByte(src.text[start:], '\n') + 1
		}
		end := len(src.text)
		if i := strings.IndexByte(src.text[start:], '\n'); i >= 0 {
			end = start + i
		}
		for start < end && (src.text[start] == ' ' || src.text[start] == '\t') {
			start++
		}
		if loc, ok := a.location(src, start, end); ok {
			a.problem(loc, "%s", rest).bad++
		}
		return nil, false
	}
	var out []*tree
	for n, t := range set {
		if t.Root == nil {
			continue
		}
		at := &tree{Tree: t, src: src}
		at.def, _ = a.location(src, 0, 0)
		if start, end, ok := definition(src.text, left, n); ok {
			at.def, _ = a.location(src, start, end)
			a.use(SemadexTemplateUse{Loc: at.def, Name: n, Decl: at.def, Template: true})
		} else if parse.IsEmptyTree(t.Root) && len(set) > 1 {
			continue // a file with nothing but definitions
		}
		out = append(out, at)
	}
	slices.SortFunc(out, func(a, b *tree) int { return strings.Compare(a.Name, b.Name) })
	return out, true
}

// definition finds {{define "name"}} or {{block "name" ...}}.
func definition(text, left, name string) (start, end int, ok bool) {
	for at := 0; ; {
		i := strings.Index(text[at:], left)
		if i < 0 {
			return 0, 0, false
		}
		at += i + len(left)
		rest := strings.TrimLeft(strings.TrimPrefix(text[at:], "-"), " \t\r\n")
		for _, word := range []string{"define", "block"} {
			if after, ok := strings.CutPrefix(rest, word); ok {
				q := strings.TrimLeft(after, " \t\r\n")
				if s, err := strconv.QuotedPrefix(q); err == nil {
					if n, err := strconv.Unquote(s); err == nil && n == name {
						start := len(text) - len(q) + 1
						return start, start + len(s) - 2, true
					}
				}
			}
		}
	}
}

// -- the data --

// A value is what is known about a value while a template runs.
type value struct {
	t    types.Type       // nil if unknown
	keys map[string]value // of a map written as a literal
	// fixed tells that it has no address, so that methods with a pointer receiver don't exist.
	fixed bool
	pkg   *cache.Package // from which the type is seen
}

func (v value) String() string {
	if v.t == nil {
		return "?"
	}
	s := types.TypeString(v.t, nil)
	if v.keys != nil {
		names := make([]string, 0, len(v.keys))
		for n, k := range v.keys {
			names = append(names, n+"="+k.String())
		}
		slices.Sort(names)
		s += strings.Join(names, ",")
	}
	return s + strconv.FormatBool(v.fixed)
}

func (a *templates) data(x expression) value {
	if x.e == nil {
		return value{}
	}
	info := x.pkg.TypesInfo()
	t := info.TypeOf(x.e)
	if tuple, ok := t.(*types.Tuple); ok && x.i < tuple.Len() {
		t = tuple.At(x.i).Type()
	}
	if t == nil || t == types.Typ[types.UntypedNil] {
		return value{}
	}
	t = types.Default(t)
	v := value{t: t, fixed: true, pkg: x.pkg}
	e := ast.Unparen(x.e)
	if c, ok := e.(*ast.CallExpr); ok && info.Types[c.Fun].IsType() && len(c.Args) == 1 && types.IsInterface(t) {
		return a.data(expression{x.pkg, c.Args[0], 0})
	}
	_, isMap := t.Underlying().(*types.Map)
	if !isMap && !types.IsInterface(t) {
		return v
	}
	if lit, ok := e.(*ast.CompositeLit); ok {
		v.keys = make(map[string]value)
		for _, el := range lit.Elts {
			kv, ok := el.(*ast.KeyValueExpr)
			if !ok {
				continue
			}
			if n, ok := a.text(expression{x.pkg, kv.Key, 0}); ok {
				v.keys[n] = a.data(expression{x.pkg, kv.Value, 0})
			}
		}
		return v
	}
	// A variable with one value is that value. Entries added to a map later are not known.
	if o, ok := object(info, e).(*types.Var); ok && !o.IsField() {
		if _, _, isParameter := parameter(x); !isParameter && !is[*ast.IndexExpr](e) {
			k := a.at(x.pkg, o)
			var one []expression
			for _, val := range a.values[k] {
				if t := val.pkg.TypesInfo().TypeOf(val.e); !isMap || t != nil && is[*types.Map](t.Underlying()) {
					one = append(one, val)
				}
			}
			if len(one) == 1 && !a.visited[k] && one[0].e != x.e {
				a.visited[k] = true
				defer delete(a.visited, k)
				if got := a.data(one[0]); got.t != nil {
					return got
				}
			}
		}
	}
	return v
}

type walker struct {
	a       *templates
	set     *templateSet
	trees   map[string][]*tree
	test    bool // whether it may fail on purpose
	works   bool // whether the test says that it must not fail
	visited map[string]bool
	stack   int

	// of the template that runs:
	src    *source
	vars   []templateVariable
	branch int
	mixed  bool // whether something else may run in its place
}

type templateVariable struct {
	name string
	v    value
}

func (w *walker) run(t *tree, dot value) {
	k := fmt.Sprintf("%p %s", t.Tree, dot)
	if w.visited[k] || w.stack > 50 {
		return
	}
	w.visited[k] = true
	if dot.t == nil && w.ran(t) {
		return
	}
	old := *w
	w.stack++
	w.src, w.vars, w.branch = t.src, []templateVariable{{"$", dot}}, 0
	// Of several definitions with a name the last one counts. Which that is isn't always clear.
	w.mixed = w.mixed || w.set.mixed || len(w.trees[t.Name]) > 1
	w.list(t.Root, dot)
	w.src, w.vars, w.branch, w.stack, w.mixed = old.src, old.vars, old.branch, old.stack, old.mixed
}

// ran reports whether a template ran with known data.
func (w *walker) ran(t *tree) bool {
	p := fmt.Sprintf("%p ", t.Tree)
	for k := range w.visited {
		if strings.HasPrefix(k, p) && k != p+"?" {
			return true
		}
	}
	return false
}

func (w *walker) list(l *parse.ListNode, dot value) {
	if l == nil {
		return
	}
	for _, n := range l.Nodes {
		switch n := n.(type) {
		case *parse.ActionNode:
			w.pipe(n.Pipe, dot)
		case *parse.IfNode:
			mark := len(w.vars)
			w.pipe(n.Pipe, dot)
			w.branch++
			w.list(n.List, dot)
			w.list(n.ElseList, dot)
			w.branch--
			w.vars = w.vars[:mark]
		case *parse.WithNode:
			mark := len(w.vars)
			v := w.pipe(n.Pipe, dot)
			w.list(n.List, v)
			w.list(n.ElseList, dot)
			w.vars = w.vars[:mark]
		case *parse.RangeNode:
			mark := len(w.vars)
			v := w.pipe(n.Pipe, dot)
			key, elem := w.elements(v)
			if ds := n.Pipe.Decl; !n.Pipe.IsAssign && len(ds) > 0 {
				w.vars = w.vars[:mark]
				if len(ds) == 1 {
					w.vars = append(w.vars, templateVariable{ds[0].Ident[0], elem})
				} else {
					w.vars = append(w.vars, templateVariable{ds[0].Ident[0], key}, templateVariable{ds[1].Ident[0], elem})
				}
			}
			w.list(n.List, elem)
			w.vars = w.vars[:mark]
			w.list(n.ElseList, dot)
		case *parse.TemplateNode:
			var v value
			if n.Pipe != nil {
				v = w.pipe(n.Pipe, dot)
			}
			w.template(n, v)
		}
	}
}

func (w *walker) template(n *parse.TemplateNode, v value) {
	var loc protocol.Location
	// The position is that of the word or of the name.
	for at := int(n.Pos); at < len(w.src.text); at++ {
		if c := w.src.text[at]; c == '"' || c == '`' {
			q, err := strconv.QuotedPrefix(w.src.text[at:])
			if err == nil {
				loc, _ = w.a.location(w.src, at+1, at+len(q)-1)
			}
			break
		}
	}
	ts := w.trees[n.Name]
	if len(ts) > 0 {
		w.a.good[loc] = true
	}
	for _, t := range ts {
		if loc.URI != "" && t.def != loc {
			w.a.use(SemadexTemplateUse{Loc: loc, Name: n.Name, Decl: t.def, Template: true})
		}
		w.run(t, v)
	}
	if len(ts) == 0 && w.set.complete && len(w.set.sources) > 0 && loc.URI != "" {
		w.fail(loc, "no template is named %q", n.Name)
	}
}

func (w *walker) fail(loc protocol.Location, format string, args ...any) {
	if w.test || isTest(loc.URI) && !w.works {
		return
	}
	o := w.a.problem(loc, format, args...)
	if w.mixed {
		o.mixed++
	} else if w.branch > 0 {
		o.maybe++
	} else {
		o.bad++
	}
}

func (w *walker) elements(v value) (key, elem value) {
	if v.t == nil {
		return
	}
	t := v.t
	if p, ok := t.Underlying().(*types.Pointer); ok {
		t = p.Elem()
	}
	number := value{t: types.Typ[types.Int], fixed: true, pkg: v.pkg}
	switch u := t.Underlying().(type) {
	case *types.Slice:
		return number, value{t: u.Elem(), pkg: v.pkg}
	case *types.Array:
		return number, value{t: u.Elem(), fixed: v.fixed, pkg: v.pkg}
	case *types.Map:
		e := value{t: u.Elem(), fixed: true, pkg: v.pkg}
		if v.keys != nil && types.IsInterface(u.Elem()) {
			e = value{}
		}
		return value{t: u.Key(), fixed: true, pkg: v.pkg}, e
	case *types.Chan:
		return number, value{t: u.Elem(), fixed: true, pkg: v.pkg}
	case *types.Basic:
		if u.Info()&types.IsInteger != 0 {
			return number, value{t: t, fixed: true, pkg: v.pkg}
		}
	case *types.Signature:
		// An iterator.
		if u.Params().Len() == 1 {
			if y, ok := u.Params().At(0).Type().Underlying().(*types.Signature); ok {
				switch y.Params().Len() {
				case 1:
					e := value{t: y.Params().At(0).Type(), fixed: true, pkg: v.pkg}
					return e, e
				case 2:
					return value{t: y.Params().At(0).Type(), fixed: true, pkg: v.pkg}, value{t: y.Params().At(1).Type(), fixed: true, pkg: v.pkg}
				}
			}
		}
	}
	return
}

func (w *walker) pipe(p *parse.PipeNode, dot value) value {
	if p == nil {
		return value{}
	}
	var v value
	for i, c := range p.Cmds {
		v = w.command(c, dot, v, i > 0)
	}
	for _, d := range p.Decl {
		if p.IsAssign {
			for i := range slices.Backward(w.vars) {
				if w.vars[i].name == d.Ident[0] {
					if w.vars[i].v.String() != v.String() {
						w.vars[i].v = value{} // one of several
					}
					break
				}
			}
		} else {
			w.vars = append(w.vars, templateVariable{d.Ident[0], v})
		}
	}
	return v
}

func (w *walker) command(c *parse.CommandNode, dot, final value, piped bool) value {
	args := len(c.Args) - 1
	if piped {
		args++
	}
	var given []value
	for _, n := range c.Args[1:] {
		given = append(given, w.node(n, dot, 0, false))
	}
	if piped {
		given = append(given, final)
	}
	if id, ok := c.Args[0].(*parse.IdentifierNode); ok {
		return w.function(id, given)
	}
	return w.node(c.Args[0], dot, args, true)
}

// node returns the value of an operand. args is how many arguments follow it.
func (w *walker) node(n parse.Node, dot value, args int, first bool) value {
	basic := func(k types.BasicKind) value { return value{t: types.Typ[k], fixed: true} }
	switch n := n.(type) {
	case *parse.DotNode:
		return dot
	case *parse.StringNode:
		return basic(types.String)
	case *parse.BoolNode:
		return basic(types.Bool)
	case *parse.NumberNode:
		if n.IsInt {
			return basic(types.Int)
		}
	case *parse.PipeNode:
		mark := len(w.vars)
		v := w.pipe(n, dot)
		w.vars = w.vars[:mark]
		return v
	case *parse.IdentifierNode:
		return w.function(n, nil)
	case *parse.FieldNode:
		return w.fields(dot, n.Ident, "."+strings.Join(n.Ident, "."), int(n.Pos), args)
	case *parse.VariableNode:
		for _, v := range slices.Backward(w.vars) {
			if v.name == n.Ident[0] {
				if len(n.Ident) == 1 {
					return v.v
				}
				return w.fields(v.v, n.Ident[1:], strings.Join(n.Ident, "."), int(n.Pos), args)
			}
		}
	case *parse.ChainNode:
		return w.fields(w.node(n.Node, dot, 0, false), n.Field, "."+strings.Join(n.Field, "."), int(n.Pos), args)
	}
	return value{}
}

// fields looks up .A.B.C. The parser gives the place of a part of it.
func (w *walker) fields(v value, names []string, text string, pos, args int) value {
	at := -1
	if limit := min(pos+len(text), len(w.src.text)); limit > 0 {
		at = strings.LastIndex(w.src.text[:limit], text)
	}
	if at >= 0 && pos-at > len(text) {
		at = -1
	}
	if at >= 0 {
		at += len(text) - len(strings.Join(names, "."))
	}
	for i, n := range names {
		var loc protocol.Location
		if at >= 0 {
			loc, _ = w.a.location(w.src, at, at+len(n))
			at += len(n) + 1
		}
		k := 0
		if i == len(names)-1 {
			k = args
		}
		v = w.field(v, n, loc, k)
	}
	return v
}

func (w *walker) field(v value, name string, loc protocol.Location, args int) value {
	if v.t == nil {
		return value{}
	}
	if k, ok := v.keys[name]; ok {
		w.a.good[loc] = true
		return k
	}
	good := func(o types.Object, t types.Type, fixed bool) value {
		if loc.URI != "" {
			w.a.good[loc] = true
			w.declared(o, name, loc, v.pkg, false)
		}
		return value{t: t, fixed: fixed, pkg: v.pkg}
	}
	bad := func(format string, args ...any) value {
		if loc.URI != "" {
			w.fail(loc, format, args...)
		}
		return value{}
	}
	t, fixed := v.t, v.fixed
	for {
		p, ok := t.Underlying().(*types.Pointer)
		if !ok {
			break
		}
		t, fixed = p.Elem(), false
	}
	if is[*types.TypeParam](types.Unalias(t)) || t == types.Typ[types.Invalid] {
		return value{}
	}
	short := types.TypeString(v.t, func(p *types.Package) string { return p.Name() })
	if !token.IsExported(name) && !is[*types.Map](t.Underlying()) && !types.IsInterface(t) {
		return bad("%s has nothing exported named %s, and templates see nothing else", short, name)
	}
	o, index, _ := types.LookupFieldOrMethod(t, true, nil, name)
	if o == nil && index != nil {
		if f := onlyField(t, name); f != nil { // Go finds it ambiguous
			o = f
		}
	}
	switch o := o.(type) {
	case *types.Func:
		sig := o.Signature()
		if r := sig.Recv(); fixed && r != nil && is[*types.Pointer](types.Unalias(r.Type())) {
			// It may also belong to an embedded pointer.
			if types.NewMethodSet(t).Lookup(nil, name) == nil {
				return bad("method %s needs a pointer, and the template gets a %s", name, short)
			}
		}
		if n := sig.Params().Len(); args != n && !(sig.Variadic() && args >= n-1) {
			w.declared(o, name, loc, v.pkg, false)
			return bad("%s takes %s, not %d", name, plural(n, "argument"), args)
		}
		if sig.Results().Len() == 0 {
			return good(o, nil, true)
		}
		return good(o, sig.Results().At(0).Type(), true)
	case *types.Var:
		return good(o, o.Type(), fixed)
	}
	switch u := t.Underlying().(type) {
	case *types.Interface:
		w.a.good[loc] = true
		return value{} // whatever is in it
	case *types.Map:
		w.a.good[loc] = true
		if b, ok := u.Key().Underlying().(*types.Basic); ok && b.Info()&types.IsString != 0 {
			return value{t: u.Elem(), fixed: true, pkg: v.pkg}
		}
	}
	return bad("%s has no field or method %s", short, name)
}

// onlyField finds an exported field as reflect does, which doesn't mind methods of the same name in
// other embedded types.
func onlyField(t types.Type, name string) (found *types.Var) {
	seen := make(map[types.Type]bool)
	for level := []types.Type{t}; len(level) > 0 && found == nil; {
		var next []types.Type
		for _, t := range level {
			t = types.Unalias(t)
			if p, ok := t.Underlying().(*types.Pointer); ok {
				t = types.Unalias(p.Elem())
			}
			s, ok := t.Underlying().(*types.Struct)
			if !ok || seen[t] {
				continue
			}
			seen[t] = true
			for f := range s.Fields() {
				if f.Name() == name {
					if found != nil {
						return nil
					}
					found = f
				} else if f.Embedded() {
					next = append(next, f.Type())
				}
			}
		}
		level = next
	}
	return found
}

func plural(n int, what string) string {
	if n == 1 {
		return "1 " + what
	}
	return strconv.Itoa(n) + " " + what + "s"
}

func (w *walker) declared(o types.Object, name string, loc protocol.Location, pkg *cache.Package, key bool) {
	if pkg == nil || !o.Pos().IsValid() {
		return
	}
	decl, err := ObjectLocation(w.a.ctx, pkg.FileSet(), w.a.snapshot, o)
	if err != nil {
		return
	}
	w.a.use(SemadexTemplateUse{Loc: loc, Name: name, Decl: decl, Key: key, Type: types.ObjectString(o, func(p *types.Package) string { return p.Name() })})
}

var templateBuiltins = map[string]types.BasicKind{
	"and": 0, "or": 0, "call": 0, "index": 0, "slice": 0,
	"html": types.String, "js": types.String, "urlquery": types.String, "print": types.String, "printf": types.String, "println": types.String,
	"len": types.Int, "not": types.Bool, "eq": types.Bool, "ge": types.Bool, "gt": types.Bool, "le": types.Bool, "lt": types.Bool, "ne": types.Bool,
	"break": 0, "continue": 0,
}

func (w *walker) function(n *parse.IdentifierNode, given []value) value {
	var loc protocol.Location
	if at := int(n.Pos); at >= 0 && at+len(n.Ident) <= len(w.src.text) && w.src.text[at:at+len(n.Ident)] == n.Ident {
		loc, _ = w.a.location(w.src, at, at+len(n.Ident))
	}
	f, ok := w.set.funcs[n.Ident]
	if !ok {
		kind, ok := templateBuiltins[n.Ident]
		if !ok {
			if w.set.allFuncs && loc.URI != "" && !w.test && (w.works || !isTest(loc.URI)) {
				w.a.problem(loc, "function %q is not defined", n.Ident).bad++
			}
			return value{}
		}
		switch n.Ident {
		case "and", "or":
			for _, g := range given {
				if g.t == nil || g.String() != given[0].String() {
					return value{}
				}
			}
			if len(given) > 0 {
				return given[0]
			}
		case "slice":
			if len(given) > 0 {
				return given[0]
			}
		case "index":
			if len(given) == 0 {
				return value{}
			}
			v := given[0]
			for range given[1:] {
				if v.keys != nil {
					return value{}
				}
				_, v = w.elements(v)
			}
			return v
		}
		if kind == 0 {
			return value{}
		}
		return value{t: types.Typ[kind], fixed: true}
	}
	info := f.pkg.TypesInfo()
	if o := object(info, f.e); o != nil && loc.URI != "" && is[*types.Func](o) {
		w.declared(o, n.Ident, loc, f.pkg, true)
	}
	t := info.TypeOf(f.e)
	if t == nil {
		return value{}
	}
	sig, ok := t.Underlying().(*types.Signature)
	if !ok {
		return value{}
	}
	if k := sig.Params().Len(); len(given) != k && !(sig.Variadic() && len(given) >= k-1) && loc.URI != "" {
		w.fail(loc, "%s takes %s, not %d", n.Ident, plural(k, "argument"), len(given))
	}
	if sig.Results().Len() == 0 {
		return value{}
	}
	return value{t: sig.Results().At(0).Type(), fixed: true, pkg: f.pkg}
}

// works reports whether a test fails if a call returns an error. Others may want the error.
func works(pgf *parsego.File, call *ast.CallExpr) bool {
	cur, ok := pgf.Cursor().FindByPos(call.Pos(), call.End())
	for ok && cur.Node() != call {
		cur, ok = cur.FirstChild()
	}
	if !ok {
		return false
	}
	called := func(e ast.Expr) string {
		if c, ok := ast.Unparen(e).(*ast.CallExpr); ok {
			switch f := ast.Unparen(c.Fun).(type) {
			case *ast.Ident:
				return f.Name
			case *ast.SelectorExpr:
				return f.Sel.Name
			}
		}
		return ""
	}
	wantsNone := func(name string) bool {
		switch name = strings.TrimSuffix(strings.ToLower(name), "f"); name {
		case "must", "noerror", "noerr", "nilerror", "nil", "check", "checkerror", "checkerr", "fatalif", "fatalonerror":
			return true
		}
		return false
	}
	fails := func(s *ast.IfStmt, err string) bool {
		c, ok := ast.Unparen(s.Cond).(*ast.BinaryExpr)
		if !ok || c.Op != token.NEQ {
			return false
		}
		x, ok := c.X.(*ast.Ident)
		y, isNil := c.Y.(*ast.Ident)
		return ok && isNil && x.Name == err && y.Name == "nil" && slices.ContainsFunc(s.Body.List, func(s ast.Stmt) bool {
			e, ok := s.(*ast.ExprStmt)
			return ok && slices.Contains([]string{"Fatal", "Fatalf", "Fatalln", "Error", "Errorf", "Fail", "FailNow", "panic", "Panic", "Panicf", "Exit"}, called(e.X))
		})
	}
	switch p := cur.Parent().Node().(type) {
	case *ast.CallExpr:
		return wantsNone(called(p))
	case *ast.AssignStmt:
		id, ok := p.Lhs[len(p.Lhs)-1].(*ast.Ident)
		if !ok {
			return false
		}
		if s, ok := cur.Parent().Parent().Node().(*ast.IfStmt); ok && s.Init == p {
			return fails(s, id.Name)
		}
		next, ok := cur.Parent().NextSibling()
		if !ok {
			return false
		}
		switch s := next.Node().(type) {
		case *ast.IfStmt:
			return s.Init == nil && fails(s, id.Name)
		case *ast.ExprStmt:
			c, ok := s.X.(*ast.CallExpr)
			return ok && wantsNone(called(c)) && slices.ContainsFunc(c.Args, func(e ast.Expr) bool {
				x, ok := e.(*ast.Ident)
				return ok && x.Name == id.Name
			})
		}
	}
	return false
}
