// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"go/ast"
	"go/token"
	"go/types"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"unicode"
	"unicode/utf8"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A SemadexGraph says which declarations of the project use which. It errs on the side of too many
// uses: a method counts as used by its type if any known interface has a method of that name.
type SemadexGraph struct {
	Decls []*SemadexDecl
	Dirs  map[string]*SemadexDir // the packages, with their tests, by folder

	starts  map[string]bool // files with something that runs at the start
	byPlace map[place]int
	uses    [][]int // by declaration
	users   [][]int // the other way round
}

// A SemadexDecl is a declaration at the top level of a file, or everything that runs when a package
// is loaded.
type SemadexDecl struct {
	Path       string
	Line       int
	Start, End int // offsets
	Name       string
	Kind       string // func, method, type, var, const; "" for what runs at the start
	Test       bool   // in a test file
	Generated  bool
	Owner      int // the type of a method, or -1
	Group      int // number of the group of constants, or -1

	api, root, runs bool // other modules see it; used from outside Go; its value comes from a call
}

// A SemadexDir is one folder.
type SemadexDir struct {
	Init, TestInit int  // what runs at the start, in the program and in the tests
	Main           bool // it is a program
	Embeds         bool // files of it get into the program
	Support        bool // made for tests
}

type place struct {
	path   string
	offset int
}

// Methods that libraries look for, whatever they accept.
var wellKnown = strings.Fields(`String GoString Error Format Is As Unwrap Read Write Close Seek ReadAt WriteAt ReadFrom WriteTo
	ReadByte WriteByte ReadRune WriteString Len Less Swap Push Pop ServeHTTP RoundTrip Scan Value Lock Unlock
	MarshalJSON UnmarshalJSON MarshalJSONTo UnmarshalJSONFrom MarshalText UnmarshalText AppendText MarshalBinary UnmarshalBinary AppendBinary
	MarshalXML UnmarshalXML MarshalXMLAttr UnmarshalXMLAttr MarshalYAML UnmarshalYAML MarshalTOML UnmarshalTOML GobEncode GobDecode
	IsZero LogValue Set Type`)

// SemadexUses builds the graph of the snapshots that each hands to add. Files below the roots that
// are in none of them count too, as far as their text tells.
func SemadexUses(ctx context.Context, roots []string, each func(add func(*cache.Snapshot) error) error) (*SemadexGraph, error) {
	b := &usesBuilder{
		SemadexGraph: &SemadexGraph{Dirs: make(map[string]*SemadexDir), byPlace: make(map[place]int), starts: make(map[string]bool)},
		seen:         make(map[string]bool),
		interfaces:   make(map[string]bool),
		packages:     make(map[string]int),
	}
	for _, n := range wellKnown {
		b.interfaces[n] = true
	}
	if err := each(func(snapshot *cache.Snapshot) error { return b.addAll(ctx, snapshot) }); err != nil {
		return nil, err
	}
	b.outside = make(map[string]bool)
	for _, root := range roots {
		b.names(root)
	}
	b.link()
	return b.SemadexGraph, nil
}

func (b *usesBuilder) addAll(ctx context.Context, snapshot *cache.Snapshot) error {
	all, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return err
	}
	// The variant for tests has all files of a package.
	widest := make(map[metadata.PackagePath]*metadata.Package)
	for _, mp := range all {
		if mp.IsIntermediateTestVariant() || len(mp.CompiledGoFiles) == 0 {
			continue
		}
		if old := widest[mp.PkgPath]; old == nil || len(mp.CompiledGoFiles) > len(old.CompiledGoFiles) {
			widest[mp.PkgPath] = mp
		}
	}
	var ids []metadata.PackageID
	for _, mp := range widest {
		if !slices.ContainsFunc(mp.CompiledGoFiles, func(uri protocol.DocumentURI) bool { return !b.seen[uri.Path()] }) {
			continue // a module that another one brought
		}
		ids = append(ids, mp.ID)
		dir := mp.CompiledGoFiles[0].DirPath()
		if b.Dirs[dir] == nil {
			b.Dirs[dir] = &SemadexDir{Init: b.add(&SemadexDecl{Path: dir, Owner: -1, Group: -1}), TestInit: b.add(&SemadexDecl{Path: dir, Test: true, Owner: -1, Group: -1})}
		}
	}
	slices.Sort(ids)
	if err := snapshot.SemadexEach(ctx, ids, func(pkg *cache.Package) { b.collect(snapshot, pkg) }); err != nil {
		return err
	}
	return ctx.Err()
}

type usesBuilder struct {
	*SemadexGraph
	mu         sync.Mutex
	seen       map[string]bool // files
	interfaces map[string]bool // names of methods of interfaces
	packages   map[string]int  // how many names of it are known
	pending    []use
	receivers  []use
	outside    map[string]bool // names in files that aren't Go or not in this build
	templates  map[string]bool // names after a dot in templates
	groups     int
}

type use struct {
	from int
	to   place
}

func (b *usesBuilder) add(d *SemadexDecl) int {
	b.Decls = append(b.Decls, d)
	return len(b.Decls) - 1
}

// collect adds the declarations of a package, and what they use.
func (b *usesBuilder) collect(snapshot *cache.Snapshot, pkg *cache.Package) {
	b.mu.Lock()
	defer b.mu.Unlock()
	mp, info := pkg.Metadata(), pkg.TypesInfo()
	b.interfacesOf(pkg.Types(), make(map[string]bool))
	internal := strings.Contains("/"+string(mp.PkgPath)+"/", "/internal/")
	for _, pgf := range pkg.CompiledGoFiles() {
		path := pgf.URI.Path()
		dir := b.Dirs[pgf.URI.DirPath()]
		if b.seen[path] || dir == nil {
			continue
		}
		b.seen[path] = true
		test := strings.HasSuffix(path, "_test.go")
		dir.Main = dir.Main || mp.Name == "main"
		start := dir.Init
		if test {
			start = dir.TestInit
		}
		at := func(p token.Pos) int { return pgf.Tok.Offset(p) }
		for _, spec := range pgf.File.Imports {
			name := metadata.UnquoteImportPath(spec)
			dir.Support = dir.Support || !test && name == "testing"
			b.starts[path] = b.starts[path] || spec.Name != nil && spec.Name.Name == "_"
			dir.Embeds = dir.Embeds || !test && name == "embed"
			if dep := snapshot.Metadata(mp.DepsByImpPath[name]); dep != nil && len(dep.CompiledGoFiles) > 0 {
				if to := b.Dirs[dep.CompiledGoFiles[0].DirPath()]; to != nil && to != dir {
					b.pending = append(b.pending, use{start, place{path: b.Decls[to.Init].Path, offset: -1}})
				}
			}
		}
		declare := func(id *ast.Ident, whole ast.Node, kind string) int {
			d := &SemadexDecl{Path: path, Line: pgf.Tok.Line(id.Pos()), Start: at(whole.Pos()), End: at(whole.End()), Name: id.Name, Kind: kind,
				Test: test, Generated: ast.IsGenerated(pgf.File), Owner: -1, Group: -1}
			d.api = !test && !internal && mp.Name != "main" && ast.IsExported(id.Name)
			n := b.add(d)
			b.byPlace[place{path, at(id.Pos())}] = n
			return n
		}
		// mentions adds what is named below a node.
		mentions := func(n ast.Node, from ...int) (calls bool) {
			ast.Inspect(n, func(n ast.Node) bool {
				switch n := n.(type) {
				case *ast.CallExpr:
					calls = calls || !info.Types[n.Fun].IsType()
				case *ast.InterfaceType:
					if t, ok := info.TypeOf(n).(*types.Interface); ok {
						b.methodsOf(t)
					}
				case *ast.BasicLit:
					if n.Kind == token.STRING && strings.Contains(n.Value, "{{") {
						b.template(n.Value)
					}
				case *ast.Ident:
					obj := info.Uses[n]
					switch o := obj.(type) {
					case nil:
						return true
					case *types.Func:
						obj = o.Origin()
					case *types.Var:
						if o.IsField() {
							return true
						}
					}
					if obj.Pkg() == nil || !obj.Pos().IsValid() {
						return true
					}
					tok := pkg.FileSet().File(obj.Pos())
					if tok == nil {
						return true
					}
					to := place{tok.Name(), tok.Offset(obj.Pos())}
					for _, f := range from {
						b.pending = append(b.pending, use{f, to})
					}
				}
				return true
			})
			return calls
		}
		for _, d := range pgf.File.Decls {
			switch d := d.(type) {
			case *ast.FuncDecl:
				if d.Recv == nil && (d.Name.Name == "init" || d.Name.Name == "_") {
					mentions(d, start)
					b.starts[path] = true
					continue
				}
				kind := "func"
				if d.Recv != nil {
					kind = "method"
				}
				n := declare(d.Name, d, kind)
				b.Decls[n].root = fromOutside(d.Doc) || kind == "func" && !test && mp.Name == "main" && d.Name.Name == "main"
				mentions(d, n)
				if f, ok := info.Defs[d.Name].(*types.Func); ok && d.Recv != nil {
					t := f.Signature().Recv().Type()
					if p, ok := types.Unalias(t).(*types.Pointer); ok {
						t = p.Elem()
					}
					if t, ok := types.Unalias(t).(*types.Named); ok {
						if tok := pkg.FileSet().File(t.Obj().Pos()); tok != nil {
							b.receivers = append(b.receivers, use{n, place{tok.Name(), tok.Offset(t.Obj().Pos())}})
						}
					}
				}
			case *ast.GenDecl:
				group := -1
				if d.Tok == token.CONST && d.Lparen.IsValid() {
					group = b.groups
					b.groups++
				}
				for _, spec := range d.Specs {
					whole := ast.Node(spec)
					if !d.Lparen.IsValid() {
						whole = d
					}
					switch spec := spec.(type) {
					case *ast.TypeSpec:
						if spec.Name.Name != "_" {
							mentions(spec, declare(spec.Name, whole, "type"))
						}
					case *ast.ValueSpec:
						var names []int
						for _, id := range spec.Names {
							if id.Name != "_" {
								n := declare(id, whole, d.Tok.String())
								b.Decls[n].Group = group
								b.Decls[n].root = fromOutside(d.Doc) || fromOutside(spec.Doc)
								names = append(names, n)
							}
						}
						if mentions(spec, names...) && d.Tok == token.VAR {
							// It runs in any case.
							b.starts[path] = true
							for _, n := range names {
								b.Decls[n].runs = true
							}
							for _, v := range spec.Values {
								mentions(v, start)
							}
						}
					}
				}
			}
		}
	}
}

// fromOutside tells whether something other than Go code uses a declaration.
func fromOutside(doc *ast.CommentGroup) bool {
	return doc != nil && slices.ContainsFunc(doc.List, func(c *ast.Comment) bool {
		return strings.HasPrefix(c.Text, "//export ") || strings.HasPrefix(c.Text, "//go:linkname ") || strings.HasPrefix(c.Text, "//go:wasmexport ")
	})
}

// interfacesOf learns the names of the methods of interfaces, in a package and all below it.
func (b *usesBuilder) interfacesOf(pkg *types.Package, seen map[string]bool) {
	if seen[pkg.Path()] {
		return
	}
	seen[pkg.Path()] = true
	// One that is only mentioned by another has just what that needs, until it is imported itself.
	if n := pkg.Scope().Len(); n > b.packages[pkg.Path()] {
		b.packages[pkg.Path()] = n
	} else {
		return
	}
	for _, name := range pkg.Scope().Names() {
		if t, ok := pkg.Scope().Lookup(name).(*types.TypeName); ok {
			if i, ok := t.Type().Underlying().(*types.Interface); ok {
				b.methodsOf(i)
			}
		}
	}
	for _, p := range pkg.Imports() {
		b.interfacesOf(p, seen)
	}
}

func (b *usesBuilder) methodsOf(t *types.Interface) {
	for m := range t.Methods() {
		b.interfaces[m.Name()] = true
	}
}

var (
	word      = regexp.MustCompile(`[\pL_][\pL\pN_]*`)
	afterADot = regexp.MustCompile(`\.([\pL_][\pL\pN_]*)`)
	action    = regexp.MustCompile(`(?s)\{\{.*?\}\}`)
)

func (b *usesBuilder) template(text string) {
	if b.templates == nil {
		b.templates = make(map[string]bool)
	}
	for _, a := range action.FindAllString(text, -1) {
		for _, m := range afterADot.FindAllStringSubmatch(a, -1) {
			b.templates[m[1]] = true
		}
	}
}

// names reads the names in files that the type checker doesn't see: Go files of other builds,
// assembler, and templates.
func (b *usesBuilder) names(root string) {
	filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if name := d.Name(); d.IsDir() {
			if path != root && (name == "node_modules" || name == "vendor" || strings.HasPrefix(name, ".")) {
				return fs.SkipDir
			}
			return nil
		}
		ext := filepath.Ext(path)
		code := ext == ".s" || ext == ".go" && !b.seen[path] && !strings.Contains(filepath.ToSlash(path), "/testdata/")
		page := slices.Contains([]string{".tmpl", ".tpl", ".gotmpl", ".gohtml", ".html", ".gotext", ".template"}, ext)
		if !code && !page {
			return nil
		}
		if i, err := d.Info(); err != nil || !i.Mode().IsRegular() || i.Size() > 2<<20 {
			return nil
		}
		text, err := os.ReadFile(path)
		if err != nil {
			return nil
		}
		if page {
			b.template(string(text))
			return nil
		}
		for _, w := range word.FindAllString(string(text), -1) {
			b.outside[w] = true
		}
		return nil
	})
}

// link turns places into declarations.
func (b *usesBuilder) link() {
	for dir, d := range b.Dirs {
		b.byPlace[place{dir, -1}] = d.Init
	}
	b.uses = make([][]int, len(b.Decls))
	connect := func(from, to int) {
		if from != to {
			b.uses[from] = append(b.uses[from], to)
		}
	}
	for _, u := range b.pending {
		if to, ok := b.byPlace[u.to]; ok {
			connect(u.from, to)
		}
	}
	for _, u := range b.receivers {
		owner, ok := b.byPlace[u.to]
		if !ok {
			continue
		}
		m := b.Decls[u.from]
		m.Owner = owner
		m.api = m.api && ast.IsExported(m.Name)
		if b.interfaces[m.Name] || b.templates[m.Name] {
			connect(owner, u.from)
		}
	}
	for _, d := range b.Dirs {
		connect(d.TestInit, d.Init)
	}
	for n, d := range b.Decls {
		d.root = d.root || b.outside[d.Name]
		if d.IsTest() || d.Test && d.Name == "TestMain" {
			connect(n, b.Dirs[filepath.Dir(d.Path)].TestInit)
		}
		if d.Test && d.Name == "TestMain" {
			connect(b.Dirs[filepath.Dir(d.Path)].TestInit, n)
		}
	}
	b.users = make([][]int, len(b.Decls))
	for from := range b.uses {
		slices.Sort(b.uses[from])
		b.uses[from] = slices.Compact(b.uses[from])
		for _, to := range b.uses[from] {
			b.users[to] = append(b.users[to], from)
		}
	}
}

// IsTest reports whether `go test -run` can run it.
func (d *SemadexDecl) IsTest() bool {
	return d.Test && d.Kind == "func" && slices.ContainsFunc([]string{"Test", "Example", "Fuzz"}, d.starts) && d.Name != "TestMain"
}

func (d *SemadexDecl) starts(with string) bool {
	rest, ok := strings.CutPrefix(d.Name, with)
	first, _ := utf8.DecodeRuneInString(rest)
	return ok && (rest == "" || !unicode.IsLower(first))
}

func reach(from []int, next [][]int) []bool {
	seen := make([]bool, len(next))
	from = slices.Clone(from)
	for len(from) > 0 {
		n := from[len(from)-1]
		from = from[:len(from)-1]
		if !seen[n] {
			seen[n] = true
			from = append(from, next[n]...)
		}
	}
	return seen
}

// Unused returns the declarations that nothing uses, and those that only tests do. What other
// modules can use counts as used, unless public is false.
func (g *SemadexGraph) Unused(public bool) (nothing, tests []*SemadexDecl) {
	var roots, more []int
	for _, d := range g.Dirs {
		roots = append(roots, d.Init)
		more = append(more, d.TestInit)
	}
	next := g.uses
	if public {
		next = slices.Clone(g.uses)
	}
	for n, d := range g.Decls {
		switch {
		case d.root || public && d.api && d.Kind != "method":
			roots = append(roots, n)
		case d.IsTest() || d.Test && d.starts("Benchmark"):
			more = append(more, n)
		}
		if public && d.api && d.Owner >= 0 {
			next[d.Owner] = append(slices.Clone(next[d.Owner]), n)
		}
	}
	program := reach(roots, next)
	withTests := reach(append(more, roots...), next)
	groups := make(map[int]bool)
	for n, d := range g.Decls {
		if d.Group >= 0 && withTests[n] {
			groups[d.Group] = true
		}
	}
	for n, d := range g.Decls {
		if program[n] || d.Kind == "" || d.Generated || d.runs || groups[d.Group] || d.Owner >= 0 && !program[d.Owner] && (!withTests[d.Owner] || withTests[n]) {
			continue // a method goes with its type
		}
		if !withTests[n] {
			nothing = append(nothing, d)
		} else if !d.Test && !g.Dirs[filepath.Dir(d.Path)].Support {
			tests = append(tests, d)
		}
	}
	return nothing, tests
}

// Affected returns the tests that can notice a change, given by lines of files; nil stands for a
// whole file, and an empty range for the place where code was taken out. It also returns files that no test is known to depend on.
func (g *SemadexGraph) Affected(changes map[string][]protocol.Range, everything bool) (tests []*SemadexDecl, unknown []string) {
	next := slices.Clone(g.users)
	for n, d := range g.Decls {
		// What its value comes from can do more than give a value, such as register something.
		if d.runs {
			dir := g.Dirs[filepath.Dir(d.Path)]
			start := dir.Init
			if d.Test {
				start = dir.TestInit
			}
			next[n] = append(slices.Clone(next[n]), start)
		}
	}
	byFile := make(map[string][]int)
	for n, d := range g.Decls {
		if d.Kind != "" {
			byFile[d.Path] = append(byFile[d.Path], n)
		}
	}
	var from []int
	for path, ranges := range changes {
		dir := filepath.Dir(path)
		if filepath.Ext(path) != ".go" {
			at, below := dir, ""
			for g.Dirs[at] == nil && at != filepath.Dir(at) {
				at, below = filepath.Dir(at), "/"+filepath.Base(at)+below
			}
			switch d := g.Dirs[at]; {
			case d == nil:
				unknown = append(unknown, path)
			case strings.HasPrefix(below+"/", "/testdata/"):
				from = append(from, d.TestInit)
			case d.Embeds || filepath.Ext(path) == ".s" || filepath.Ext(path) == ".c" || filepath.Ext(path) == ".h":
				from = append(from, d.Init)
			default:
				unknown = append(unknown, path)
			}
			continue
		}
		d := g.Dirs[dir]
		if d == nil {
			unknown = append(unknown, path)
			continue
		}
		start := d.Init
		if strings.HasSuffix(path, "_test.go") {
			start = d.TestInit
		}
		if ranges == nil {
			from = append(from, byFile[path]...)
			if g.starts[path] || len(byFile[path]) == 0 {
				from = append(from, start)
			}
			continue
		}
		src, err := os.ReadFile(path)
		if err != nil {
			from = append(from, start) // deleted
			continue
		}
		lines := lineStarts(src)
		for _, r := range ranges {
			a, b := lines(int(r.Start.Line)), lines(int(r.End.Line))
			inside := false
			for _, n := range byFile[path] {
				if d := g.Decls[n]; d.Start < b && a < d.End || d.Start < a && b < d.End {
					from = append(from, n)
					inside = inside || d.Start <= a && b <= d.End+1
				}
			}
			if !inside && (a == b || !onlyComments(string(src[a:b]))) {
				from = append(from, start)
			}
		}
	}
	seen := reach(from, next)
	for n, d := range g.Decls {
		if d.IsTest() && (everything || seen[n]) {
			tests = append(tests, d)
		}
	}
	slices.Sort(unknown)
	return tests, unknown
}

func lineStarts(src []byte) func(int) int {
	starts := []int{0}
	for i, c := range src {
		if c == '\n' {
			starts = append(starts, i+1)
		}
	}
	return func(line int) int {
		if line >= len(starts) {
			return len(src)
		}
		return starts[line]
	}
}

func onlyComments(text string) bool {
	for l := range strings.Lines(text) {
		if l = strings.TrimSpace(l); l != "" && !strings.HasPrefix(l, "//") {
			return false
		}
	}
	return true
}
