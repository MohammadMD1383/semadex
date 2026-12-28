// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/format"
	"go/parser"
	"go/token"
	"go/types"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/diff"
	"golang.org/x/tools/internal/moremaps"
	"golang.org/x/tools/internal/refactor"
	"golang.org/x/tools/internal/stdlib"
)

// A rewrite replaces a range of a file. Rewrites may nest, as in f(f(1)): text is computed when
// the enclosing one asks for it.
type rewrite struct {
	start, end token.Pos
	text       func() string
}

// A changeFile is a type-checked file that a refactoring changes.
type changeFile struct {
	pkg      *cache.Package
	pgf      *parsego.File
	rewrites []rewrite
	imports  map[string]string // package path -> prefix, for imports added here
}

// A changeSet collects what a refactoring does to many files.
type changeSet struct {
	ctx      context.Context
	snapshot *cache.Snapshot
	files    map[protocol.DocumentURI]*changeFile
}

func newChangeSet(ctx context.Context, snapshot *cache.Snapshot) *changeSet {
	return &changeSet{ctx: ctx, snapshot: snapshot, files: make(map[protocol.DocumentURI]*changeFile)}
}

// load type-checks the narrowest package of each file, all in one go.
func (c *changeSet) load(uris []protocol.DocumentURI) error {
	ids := make(map[protocol.DocumentURI]PackageID)
	need := make(map[PackageID]bool)
	for _, uri := range uris {
		if c.files[uri] != nil || ids[uri] != "" {
			continue
		}
		mp, err := c.snapshot.NarrowestMetadataForFile(c.ctx, uri)
		if err != nil {
			return err
		}
		ids[uri], need[mp.ID] = mp.ID, true
	}
	pkgs, err := c.snapshot.TypeCheck(c.ctx, moremaps.KeySlice(need)...)
	if err != nil {
		return err
	}
	byID := make(map[PackageID]*cache.Package)
	for _, p := range pkgs {
		byID[p.Metadata().ID] = p
	}
	for uri, id := range ids {
		pgf, err := byID[id].File(uri)
		if err != nil {
			return err
		}
		if pgf.Fixed() || len(byID[id].ParseErrors()) > 0 {
			return fmt.Errorf("%s has syntax errors; fix them first", c.show(uri))
		}
		c.files[uri] = &changeFile{pkg: byID[id], pgf: pgf, imports: make(map[string]string)}
	}
	return nil
}

func (c *changeSet) file(uri protocol.DocumentURI) (*changeFile, error) {
	if err := c.load([]protocol.DocumentURI{uri}); err != nil {
		return nil, err
	}
	return c.files[uri], nil
}

func (f *changeFile) replace(start, end token.Pos, text string) {
	f.rewrites = append(f.rewrites, rewrite{start, end, func() string { return text }})
}

// apply adds edits made by gopls's own helpers.
func (f *changeFile) apply(edits []refactor.Edit) {
	for _, e := range edits {
		f.replace(e.Pos, e.End, string(e.NewText))
	}
}

// text returns the source of a range with all rewrites inside it done, without what is added before it.
func (f *changeFile) text(start, end token.Pos) string {
	var inside []rewrite
	for _, r := range f.rewrites {
		if r.start >= start && r.end <= end && (r.start != start || r.end != end && r.end != start) {
			inside = append(inside, r)
		}
	}
	// Outer before inner, so that inner ones are left to the outer's text function. What is only added
	// comes before what is there.
	slices.SortStableFunc(inside, func(a, b rewrite) int {
		if a.start == b.start && (a.start == a.end) != (b.start == b.end) {
			if a.start == a.end {
				return -1
			}
			return 1
		}
		return cmp.Or(cmp.Compare(a.start, b.start), cmp.Compare(b.end, a.end))
	})
	var out strings.Builder
	at := start
	for _, r := range inside {
		if r.start < at {
			continue
		}
		out.WriteString(f.source(at, r.start))
		out.WriteString(r.text())
		at = r.end
	}
	out.WriteString(f.source(at, end))
	return out.String()
}

func (f *changeFile) source(start, end token.Pos) string {
	return string(f.pgf.Src[f.pgf.Tok.Offset(start):f.pgf.Tok.Offset(end)])
}

func (f *changeFile) line(pos token.Pos) int { return f.pgf.Tok.PositionFor(pos, false).Line }

// changes turns the rewrites into edits. Files that were formatted stay formatted.
func (c *changeSet) changes() ([]protocol.DocumentChange, error) {
	var out []protocol.DocumentChange
	for uri, f := range moremaps.Sorted(c.files) {
		if len(f.rewrites) == 0 {
			continue
		}
		file := f.pgf.File
		after := []byte(f.text(file.FileStart, file.FileEnd))
		change, err := c.change(uri, f, after)
		if err != nil {
			return nil, err
		}
		if change != nil {
			out = append(out, *change)
		}
	}
	return out, nil
}

func (c *changeSet) change(uri protocol.DocumentURI, f *changeFile, after []byte) (*protocol.DocumentChange, error) {
	pgf := f.pgf
	after = f.dropImports(after)
	formatted, err := format.Source(after)
	if err != nil {
		return nil, fmt.Errorf("the result for %s would not parse: %v", c.show(uri), err)
	}
	if before, err := format.Source(pgf.Src); err == nil && bytes.Equal(before, pgf.Src) {
		after = formatted
	}
	edits, err := protocol.EditsFromDiffEdits(pgf.Mapper, diff.Bytes(pgf.Src, after))
	if err != nil || len(edits) == 0 {
		return nil, err
	}
	fh, err := c.snapshot.ReadFile(c.ctx, uri)
	if err != nil {
		return nil, err
	}
	change := protocol.DocumentChangeEdit(fh, edits)
	return &change, nil
}

// importName returns the name an import gives a package, or "" if it isn't known.
func importName(spec *ast.ImportSpec, from *types.Package) string {
	if spec.Name != nil {
		return spec.Name.Name
	}
	path := string(metadata.UnquoteImportPath(spec))
	if p := near(from, func(p *types.Package) bool { return p.Path() == path }); p != nil {
		return p.Name()
	}
	if stdlib.HasPackage(path) {
		return strings.TrimSuffix(path, "/v2")[strings.LastIndexByte(strings.TrimSuffix(path, "/v2"), '/')+1:]
	}
	return ""
}

// near finds a package among those that a package imports, and those that they import.
func near(from *types.Package, ok func(*types.Package) bool) *types.Package {
	for _, p := range from.Imports() {
		if ok(p) {
			return p
		}
	}
	for _, p := range from.Imports() {
		for _, q := range p.Imports() {
			if ok(q) {
				return q
			}
		}
	}
	return nil
}

// SemadexRepair completes edits that gopls's own refactorings make: it adds imports they forgot,
// drops those nothing needs any more, and formats.
func SemadexRepair(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	c := newChangeSet(ctx, snapshot)
	for i, ch := range changes {
		if ch.TextDocumentEdit == nil || !strings.HasSuffix(ch.TextDocumentEdit.TextDocument.URI.Path(), ".go") {
			continue
		}
		uri := ch.TextDocumentEdit.TextDocument.URI
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil, err
		}
		if _, err := fh.Content(); err != nil {
			continue // a new file
		}
		f, err := c.file(uri)
		if err != nil {
			continue // a fix for a file with syntax errors
		}
		after, _, err := protocol.ApplyEdits(f.pgf.Mapper, protocol.AsTextEdits(ch.TextDocumentEdit.Edits))
		if err != nil {
			return nil, err
		}
		change, err := c.change(uri, f, f.addImports(after))
		if err != nil {
			return nil, err
		}
		if change != nil {
			changes[i] = *change
		}
	}
	return changes, nil
}

// addImports adds imports for packages that new code names without importing them.
func (f *changeFile) addImports(src []byte) []byte {
	before := make(map[string]bool)
	for id := range f.pgf.Cursor().Preorder((*ast.SelectorExpr)(nil)) {
		if x, ok := id.Node().(*ast.SelectorExpr).X.(*ast.Ident); ok {
			before[x.Name] = true
		}
	}
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, "", src, parser.ParseComments) // with objects, for Unresolved
	if err != nil {
		return src
	}
	have := make(map[string]bool)
	for _, spec := range file.Imports {
		have[importName(spec, f.pkg.Types())] = true
	}
	unresolved := make(map[*ast.Ident]bool)
	for _, id := range file.Unresolved {
		unresolved[id] = true
	}
	var edits []diff.Edit
	base := fset.File(file.Pos()).Base()
	ast.Inspect(file, func(n ast.Node) bool {
		s, ok := n.(*ast.SelectorExpr)
		if !ok {
			return true
		}
		x, ok := s.X.(*ast.Ident)
		if !ok || !unresolved[x] || before[x.Name] || have[x.Name] || f.pkg.Types().Scope().Lookup(x.Name) != nil {
			return true
		}
		have[x.Name] = true
		p := near(f.pkg.Types(), func(p *types.Package) bool { return p.Name() == x.Name && p.Scope().Lookup(s.Sel.Name) != nil })
		if p == nil {
			return true
		}
		for _, e := range refactor.AddImportEdits(file, "", p.Path()) {
			edits = append(edits, diff.Edit{Start: int(e.Pos) - base, End: int(e.End) - base, New: string(e.NewText)})
		}
		return true
	})
	if after, err := diff.ApplyBytes(src, edits); err == nil {
		return after
	}
	return src
}

// dropImports takes out the imports that only code that is gone needed.
func (f *changeFile) dropImports(src []byte) []byte {
	info := f.pkg.TypesInfo()
	used := make(map[string]bool) // by path
	for id := range f.pgf.Cursor().Preorder((*ast.Ident)(nil)) {
		if p, ok := info.Uses[id.Node().(*ast.Ident)].(*types.PkgName); ok {
			used[p.Imported().Path()] = true
		}
	}
	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, "", src, parser.ParseComments) // with objects, for Unresolved
	if err != nil {
		return src // the caller reports it
	}
	unresolved := make(map[*ast.Ident]bool)
	for _, id := range file.Unresolved {
		unresolved[id] = true
	}
	names := make(map[string]bool)  // before a dot
	idents := make(map[string]bool) // all
	ast.Inspect(file, func(n ast.Node) bool {
		if id, ok := n.(*ast.Ident); ok {
			idents[id.Name] = true
		}
		if s, ok := n.(*ast.SelectorExpr); ok {
			if id, ok := s.X.(*ast.Ident); ok && unresolved[id] {
				names[id.Name] = true
			}
		}
		return true
	})
	base := fset.File(file.Pos()).Base()
	needless := func(spec *ast.ImportSpec) bool {
		path := metadata.UnquoteImportPath(spec)
		old := slices.IndexFunc(f.pgf.File.Imports, func(o *ast.ImportSpec) bool { return metadata.UnquoteImportPath(o) == path })
		if old < 0 && (spec.Name == nil || spec.Name.Name != "." && spec.Name.Name != "_") {
			// Inlining adds imports for code that it then simplifies away.
			name := importName(spec, f.pkg.Types())
			return name != "" && !names[name]
		}
		if old >= 0 && spec.Name != nil && spec.Name.Name == "." {
			p := info.PkgNameOf(f.pgf.File.Imports[old])
			return p != nil && !slices.ContainsFunc(p.Imported().Scope().Names(), func(n string) bool { return token.IsExported(n) && idents[n] })
		}
		if !used[string(path)] {
			return false
		}
		if spec.Name != nil {
			return spec.Name.Name != "." && spec.Name.Name != "_" && !names[spec.Name.Name]
		}
		for _, old := range f.pgf.File.Imports {
			if p := info.PkgNameOf(old); p != nil && old.Name == nil && metadata.UnquoteImportPath(old) == path {
				return !names[p.Name()]
			}
		}
		return false
	}
	cut := func(start, end token.Pos) {
		from, to := int(start)-base, int(end)-base
		// The whole line, if nothing else is on it.
		for from > 0 && (src[from-1] == ' ' || src[from-1] == '\t') {
			from--
		}
		if to < len(src) && src[to] == '\n' && (from == 0 || src[from-1] == '\n') {
			to++
		}
		src = slices.Concat(src[:from], src[to:])
	}
	for _, d := range slices.Backward(file.Decls) {
		decl, ok := d.(*ast.GenDecl)
		if !ok || decl.Tok != token.IMPORT {
			continue
		}
		drop := slices.DeleteFunc(slices.Clone(decl.Specs), func(s ast.Spec) bool { return !needless(s.(*ast.ImportSpec)) })
		if len(drop) > 0 && len(drop) == len(decl.Specs) {
			cut(decl.Pos(), decl.End())
			continue
		}
		for _, s := range slices.Backward(drop) {
			spec := s.(*ast.ImportSpec)
			end := spec.End()
			if spec.Comment != nil {
				end = spec.Comment.End()
			}
			cut(spec.Pos(), end)
		}
	}
	return src
}

// show names a file as the user knows it.
func (c *changeSet) show(uri protocol.DocumentURI) string {
	return filepath.ToSlash(strings.TrimPrefix(uri.Path(), c.snapshot.Folder().Path()+string(filepath.Separator)))
}

func (c *changeSet) at(f *changeFile, pos token.Pos) string {
	return fmt.Sprintf("%s:%d", c.show(f.pgf.URI), f.line(pos))
}

// qualify returns what to put before the name of a member of a package to use it at pos, "pkg."
// or "", and imports the package if need be.
func (f *changeFile) qualify(path, name, member string, pos token.Pos) string {
	if path == string(f.pkg.Metadata().PkgPath) {
		return ""
	}
	return f.imported(path, name, member, pos)
}

// imported is qualify for a file that leaves its package.
func (f *changeFile) imported(path, name, member string, pos token.Pos) string {
	if p, ok := f.imports[path]; ok {
		if s := f.pkg.Types().Scope().Innermost(pos); s == nil || !scopeHas(s, strings.TrimSuffix(p, "."), pos) {
			return p
		}
		// Something else has that name here, so import the package again under another.
		name += "pkg"
	}
	prefix, edits := refactor.AddImport(f.pkg.TypesInfo(), f.pgf.File, name, path, member, pos)
	if len(edits) > 0 {
		f.imports[path] = prefix
		f.apply(edits)
	}
	return prefix
}

// qualifier is like [changeFile.qualify] for [types.TypeString].
func (f *changeFile) qualifier(pos token.Pos) types.Qualifier {
	return func(p *types.Package) string {
		return strings.TrimSuffix(f.qualify(p.Path(), p.Name(), "", pos), ".")
	}
}

// A located expression was written by the user as if it stood in a certain place.
type located struct {
	c    *changeSet
	from *changeFile
	pos  token.Pos // where it was written for
	src  string
}

// in returns the expression's text for use at pos in another file: names are qualified and
// packages imported as needed there. Names that only mean something at the original place are
// refused, unless local allows them.
func (l located) in(f *changeFile, pos token.Pos, local func(types.Object) bool) (string, error) {
	expr, base, err := parseExprText(l.src)
	if err != nil {
		return "", fmt.Errorf("`%s` is not valid: %v", l.src, err)
	}
	scope := l.from.pkg.Types().Scope().Innermost(l.pos)
	if scope == nil {
		scope = l.from.pkg.TypesInfo().Scopes[l.from.pgf.File]
	}
	home := l.from.pkg.Types()
	type piece struct {
		start, end int
		text       string
	}
	var pieces []piece
	var failed error
	put := func(n ast.Node, text string) {
		pieces = append(pieces, piece{int(n.Pos()) - base, int(n.End()) - base, text})
	}
	var visit func(n ast.Node) bool
	visit = func(n ast.Node) bool {
		if failed != nil {
			return false
		}
		switch n := n.(type) {
		case *ast.FuncLit:
			failed = fmt.Errorf("a function literal can't be used here: `%s`", l.src)
			return false
		case *ast.Field:
			ast.Inspect(n.Type, visit) // names of parameters and fields declare something
			return false
		case *ast.KeyValueExpr:
			if id, ok := n.Key.(*ast.Ident); !ok || scopeHas(scope, id.Name, l.pos) {
				ast.Inspect(n.Key, visit)
			}
			ast.Inspect(n.Value, visit)
			return false
		case *ast.SelectorExpr:
			id, ok := n.X.(*ast.Ident)
			if !ok {
				ast.Inspect(n.X, visit)
				return false
			}
			_, obj := scope.LookupParent(id.Name, l.pos)
			switch obj := obj.(type) {
			case *types.PkgName:
				put(id, strings.TrimSuffix(f.qualify(obj.Imported().Path(), id.Name, n.Sel.Name, pos), "."))
			case nil:
				path, err := l.c.findPackage(l.from, id.Name, n.Sel.Name)
				if err != nil {
					failed = err
					return false
				}
				put(id, strings.TrimSuffix(f.qualify(path, id.Name, n.Sel.Name, pos), "."))
			default:
				ast.Inspect(id, visit)
			}
			return false
		case *ast.Ident:
			_, obj := scope.LookupParent(n.Name, l.pos)
			switch {
			case n.Name == "_":
			case obj == nil:
				failed = fmt.Errorf("`%s` is not defined", n.Name)
			case obj.Parent() == types.Universe:
			case obj.Parent() == home.Scope():
				if f.pkg.Types().Path() == home.Path() {
					break
				}
				if !obj.Exported() {
					failed = fmt.Errorf("`%s` is not exported, but %s needs it", n.Name, l.c.at(f, pos))
					break
				}
				put(n, f.qualify(home.Path(), home.Name(), n.Name, pos)+n.Name)
			case local != nil && local(obj):
			default:
				failed = fmt.Errorf("`%s` in `%s` is local and has no meaning at %s", n.Name, l.src, l.c.at(f, pos))
			}
		}
		return true
	}
	ast.Inspect(expr, visit)
	if failed != nil {
		return "", failed
	}
	slices.SortFunc(pieces, func(a, b piece) int { return a.start - b.start })
	var out strings.Builder
	at := 0
	for _, p := range pieces {
		out.WriteString(l.src[at:p.start])
		out.WriteString(p.text)
		at = p.end
	}
	out.WriteString(l.src[at:])
	return out.String(), nil
}

func scopeHas(s *types.Scope, name string, pos token.Pos) bool {
	_, obj := s.LookupParent(name, pos)
	return obj != nil
}

// findPackage finds the package that a file means by a name it doesn't import: one of the same
// name that its own package imports, else one of the project, else the standard library's.
func (c *changeSet) findPackage(f *changeFile, name, member string) (string, error) {
	for _, g := range f.pkg.CompiledGoFiles() {
		for _, spec := range g.File.Imports {
			if p := f.pkg.TypesInfo().PkgNameOf(spec); p != nil && p.Name() == name {
				return p.Imported().Path(), nil
			}
		}
	}
	mps, err := c.snapshot.AllMetadata(c.ctx)
	if err != nil {
		return "", err
	}
	std, other := make(map[string]bool), make(map[string]bool)
	for _, mp := range mps {
		path := string(mp.PkgPath)
		if string(mp.Name) != name || mp.ForTest != "" || !metadata.IsValidImport(f.pkg.Metadata().PkgPath, mp.PkgPath, true) || strings.HasPrefix(path, "vendor/") {
			continue
		}
		if mp.Module == nil {
			std[path] = true
		} else {
			other[path] = true
		}
	}
	for _, found := range []map[string]bool{std, other} {
		paths := moremaps.KeySlice(found)
		slices.Sort(paths)
		switch {
		case len(paths) == 1:
			return paths[0], nil
		case len(paths) > 1:
			return "", fmt.Errorf("`%s` could be any of %s; import the one you mean in %s first", name, strings.Join(paths, ", "), c.show(f.pgf.URI))
		}
	}
	var paths []string
	for path, symbols := range stdlib.PackageSymbols {
		base := strings.TrimSuffix(path, "/v2")
		if base[strings.LastIndexByte(base, '/')+1:] == name && slices.ContainsFunc(symbols, func(s stdlib.Symbol) bool { return s.Name == member }) {
			paths = append(paths, path)
		}
	}
	slices.Sort(paths)
	switch {
	case len(paths) == 1:
		return paths[0], nil
	case len(paths) > 1:
		return "", fmt.Errorf("`%s` could be any of %s; import the one you mean in %s first", name, strings.Join(paths, ", "), c.show(f.pgf.URI))
	}
	return "", fmt.Errorf("no package `%s` in this project; import it in %s first", name, c.show(f.pgf.URI))
}

// identAt returns the cursor of the identifier at a range, or false.
func (f *changeFile) identAt(rng protocol.Range) (inspector.Cursor, *ast.Ident, bool) {
	start, end, err := f.pgf.RangePos(rng)
	if err != nil {
		return inspector.Cursor{}, nil, false
	}
	cur, ok := f.pgf.Cursor().FindByPos(start, end)
	if !ok {
		return inspector.Cursor{}, nil, false
	}
	id, ok := cur.Node().(*ast.Ident)
	return cur, id, ok
}

// SemadexVerify refuses edits after which the project would not compile where it did before. It
// checks the packages of the changed files and those that import them.
func SemadexVerify(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) error {
	contents, err := changedFiles(ctx, snapshot, changes)
	if err != nil || contents == nil {
		return err
	}
	return verify(ctx, snapshot, contents)
}

// changedFiles returns the files as they would be, or nil if files move or go.
func changedFiles(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) (map[protocol.DocumentURI][]byte, error) {
	contents := make(map[protocol.DocumentURI][]byte)
	for _, ch := range changes {
		switch {
		case ch.CreateFile != nil:
			contents[ch.CreateFile.URI] = nil
		case ch.TextDocumentEdit != nil:
			uri := ch.TextDocumentEdit.TextDocument.URI
			src, created := contents[uri]
			if !created {
				fh, err := snapshot.ReadFile(ctx, uri)
				if err != nil {
					return nil, err
				}
				if src, err = fh.Content(); err != nil && !errors.Is(err, os.ErrNotExist) {
					return nil, err
				}
			}
			after, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, src), protocol.AsTextEdits(ch.TextDocumentEdit.Edits))
			if err != nil {
				return nil, err
			}
			contents[uri] = after
		default:
			return nil, nil
		}
	}
	return contents, nil
}

func verify(ctx context.Context, snapshot *cache.Snapshot, contents map[protocol.DocumentURI][]byte) error {
	found, err := newErrors(ctx, snapshot, contents, 60, snapshot.Folder().Path())
	if err != nil || len(found) == 0 {
		return err
	}
	return fmt.Errorf("the result would not compile: %s", found[0])
}

// SemadexNewErrors returns the compile errors that changes would bring, each with its place below root.
func SemadexNewErrors(ctx context.Context, snapshot *cache.Snapshot, root string, changes []protocol.DocumentChange) ([]string, error) {
	contents, err := changedFiles(ctx, snapshot, changes)
	if err != nil || contents == nil {
		return nil, err
	}
	return newErrors(ctx, snapshot, contents, 1000, root)
}

type unusedKey struct{}

// SemadexMayBeUnused lets a fix pass that leaves a variable unused, which nobody can use before it is there.
func SemadexMayBeUnused(ctx context.Context) context.Context {
	return context.WithValue(ctx, unusedKey{}, true)
}

func newErrors(ctx context.Context, snapshot *cache.Snapshot, contents map[protocol.DocumentURI][]byte, most int, root string) (out []string, _ error) {
	var files []protocol.DocumentURI // the preview no longer knows packages whose imports change
	for _, uri := range slices.Sorted(maps.Keys(contents)) {
		if !snapshot.SemadexForeign(ctx, uri) {
			files = append(files, uri)
		}
	}
	preview, release := snapshot.SemadexPreview(ctx, contents)
	defer release()
	// Loads all that changed. For a single file gopls is content with one package that has it.
	if _, err := preview.WorkspaceMetadata(ctx); err != nil {
		return nil, err
	}
	after, err := compileErrors(ctx, preview, files, most)
	if err != nil || len(after) == 0 {
		return nil, err
	}
	before, err := compileErrors(ctx, snapshot, files, most)
	if err != nil {
		return nil, err
	}
	known := make(map[string]int)
	for _, d := range before {
		known[d.Message]++
	}
	// A line that had an error may still have one of the same kind: once one method is there, the next is missing.
	left := make(map[string]int)
	key := func(s *cache.Snapshot, d *cache.Diagnostic) string {
		return d.URI.Path() + "\x00" + d.Code + "\x00" + lineOf(ctx, s, d)
	}
	was := maps.Clone(known)
	for _, d := range after {
		was[d.Message]--
	}
	for _, d := range before {
		if was[d.Message] > 0 {
			was[d.Message]--
			left[key(snapshot, d)]++
		}
	}
	for _, d := range after {
		if ctx.Value(unusedKey{}) != nil && strings.HasPrefix(d.Message, "declared and not used") {
			continue
		}
		if known[d.Message]--; known[d.Message] >= 0 || snapshot.IgnoredFile(d.URI) {
			continue
		}
		if k := key(preview, d); d.Code != "" && left[k] > 0 {
			left[k]--
			continue
		}
		line := lineOf(ctx, preview, d)
		if line != "" {
			line = ", where it would say `" + line + "`"
		}
		out = append(out, fmt.Sprintf("%s (%s%s)", d.Message, filepath.ToSlash(strings.TrimPrefix(d.URI.Path(), root+string(filepath.Separator))), line))
	}
	return out, nil
}

func lineOf(ctx context.Context, snapshot *cache.Snapshot, d *cache.Diagnostic) string {
	fh, err := snapshot.ReadFile(ctx, d.URI)
	if err != nil {
		return ""
	}
	src, err := fh.Content()
	if err != nil {
		return ""
	}
	if lines := strings.Split(string(src), "\n"); int(d.Range.Start.Line) < len(lines) {
		return strings.TrimSpace(lines[d.Range.Start.Line])
	}
	return ""
}

// compileErrors returns the errors in the packages that hold the files or import such a package, of
// which it looks at no more than most, the changed ones first.
func compileErrors(ctx context.Context, snapshot *cache.Snapshot, files []protocol.DocumentURI, most int) ([]*cache.Diagnostic, error) {
	var ids []metadata.PackageID
	seen := make(map[metadata.PackageID]bool)
	add := func(mp *metadata.Package) {
		if !seen[mp.ID] && !mp.IsIntermediateTestVariant() && len(ids) < most {
			seen[mp.ID] = true
			ids = append(ids, mp.ID)
		}
	}
	var changed []*metadata.Package
	for _, uri := range files {
		mps, err := snapshot.MetadataForFile(ctx, uri, false)
		if err != nil {
			return nil, err
		}
		changed = append(changed, mps...)
	}
	for _, mp := range changed {
		add(mp)
	}
	for _, mp := range changed {
		rdeps, err := snapshot.ReverseDependencies(ctx, mp.ID, false)
		if err != nil {
			return nil, err
		}
		for _, id := range slices.Sorted(maps.Keys(rdeps)) {
			add(rdeps[id])
		}
	}
	found, err := snapshot.PackageDiagnostics(ctx, ids...)
	if err != nil {
		return nil, err
	}
	var out []*cache.Diagnostic
	at := make(map[protocol.Location]bool) // a file can be in several packages
	for _, uri := range slices.Sorted(maps.Keys(found)) {
		for _, d := range found[uri] {
			loc := protocol.Location{URI: d.URI, Range: d.Range}
			if d.Severity == protocol.SeverityError && !at[loc] {
				at[loc] = true
				out = append(out, d)
			}
		}
	}
	return out, nil
}
