// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"fmt"
	"go/ast"
	"go/build/constraint"
	"go/parser"
	"go/token"
	"go/types"
	"maps"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/mod/modfile"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/diff"
)

// A mover computes what has to change when a file or folder gets another path.
type mover struct {
	*changeSet
	from, to string
	after    map[protocol.DocumentURI][]byte // what changes, under the old paths
	mods     map[string]string               // folder of a go.mod -> module path, "" if there is none
	others   Others
}

// Others runs do in the builds for the files that the usual one leaves out, as far as they are wanted.
type Others = func(wanted func(protocol.DocumentURI, []byte) bool, do func(*cache.Snapshot) error) error

// SemadexMove returns the edits, for files at their old paths, that keep the project working when
// from is renamed to to. It moves nothing itself.
//
// others calls a function with the project in each other build that has files which are wanted.
func SemadexMove(ctx context.Context, snapshot *cache.Snapshot, from, to string, others Others) ([]protocol.DocumentChange, error) {
	m := &mover{
		changeSet: newChangeSet(ctx, snapshot), from: filepath.Clean(from), to: filepath.Clean(to),
		after: make(map[protocol.DocumentURI][]byte), mods: make(map[string]string), others: others,
	}
	info, err := os.Stat(m.from)
	switch {
	case err != nil:
		return nil, err
	case m.unseen(m.from, info.IsDir()) != m.unseen(m.to, info.IsDir()):
		return nil, fmt.Errorf("go leaves out folders such as testdata and _examples, and only one of the two paths is in one")
	case info.IsDir():
		err = m.folder()
	case strings.HasSuffix(m.from, ".go"):
		err = m.file()
	}
	if err != nil {
		return nil, err
	}
	var changes []protocol.DocumentChange
	for _, uri := range slices.Sorted(maps.Keys(m.after)) {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil, err
		}
		src, err := fh.Content()
		if os.IsNotExist(err) {
			changes = append(changes, protocol.DocumentChangeCreate(uri)) // a go.sum
		} else if err != nil {
			return nil, err
		}
		edits, err := protocol.EditsFromDiffEdits(protocol.NewMapper(uri, src), diff.Bytes(src, m.after[uri]))
		if err != nil {
			return nil, err
		}
		if len(edits) > 0 {
			changes = append(changes, protocol.DocumentChangeEdit(fh, edits))
		}
	}
	return changes, nil
}

// unseen reports whether go leaves out the packages at a path.
func (m *mover) unseen(p string, dir bool) bool {
	if dir {
		p = filepath.Join(p, "x.go")
	}
	return strings.HasSuffix(p, ".go") && m.snapshot.IgnoredFile(protocol.URIFromPath(p))
}

// moved returns where a path is after the move.
func (m *mover) moved(p string) string {
	if p == m.from {
		return m.to
	}
	if rest, ok := strings.CutPrefix(p, m.from+string(filepath.Separator)); ok {
		return filepath.Join(m.to, rest)
	}
	return p
}

// text returns a file as it is, or as an earlier step left it.
func (m *mover) text(uri protocol.DocumentURI) []byte {
	if src, ok := m.after[uri]; ok {
		return src
	}
	fh, err := m.snapshot.ReadFile(m.ctx, uri)
	if err != nil {
		return nil
	}
	src, _ := fh.Content()
	return src
}

// module returns the folder and the path of the module that a folder belongs to. The folder need
// not exist.
func (m *mover) module(dir string) (root, modPath string) {
	for ; ; dir = filepath.Dir(dir) {
		mod, ok := m.mods[dir]
		if !ok {
			mod = modfile.ModulePath(m.text(protocol.URIFromPath(filepath.Join(dir, "go.mod"))))
			m.mods[dir] = mod
		}
		if mod != "" {
			return dir, mod
		}
		if dir == filepath.Dir(dir) {
			return "", ""
		}
	}
}

func importPath(root, modPath, dir string) string {
	rel, _ := filepath.Rel(root, dir)
	return path.Join(modPath, filepath.ToSlash(rel))
}

func (m *mover) folder() error {
	var goFiles, mods []protocol.DocumentURI // of the project
	var inside []protocol.DocumentURI        // Go files that move
	var nested []string                      // paths of modules that move
	var asmFiles []protocol.DocumentURI
	// Also those of other builds, of nested modules and in test data.
	err := walkProject(m.ctx, m.snapshot, func(uri protocol.DocumentURI, name string) {
		moves := m.moved(uri.Path()) != uri.Path()
		if strings.HasSuffix(name, ".s") {
			asmFiles = append(asmFiles, uri)
			return
		}
		if !strings.HasSuffix(name, ".go") && name != "go.mod" && name != "go.work" {
			return
		}
		if !strings.HasSuffix(name, ".go") {
			mods = append(mods, uri)
			if moves && name == "go.mod" {
				nested = append(nested, modfile.ModulePath(m.text(uri)))
			}
			return
		}
		goFiles = append(goFiles, uri)
		if moves {
			inside = append(inside, uri)
		}
	})
	if err != nil {
		return err
	}
	for _, uri := range mods {
		if err := m.modFile(uri); err != nil {
			return err
		}
	}
	root, modPath := m.module(m.from)
	if len(inside) == 0 || modPath == "" || m.moved(root) != root {
		return nil // no package gets another import path
	}
	newRoot, newMod := m.module(filepath.Dir(m.to))
	if newMod == "" {
		return fmt.Errorf("%s would be in no module", m.to)
	}
	oldPath, newPath := importPath(root, modPath, m.from), importPath(newRoot, newMod, m.to)

	// The package gets the name of its folder if it had that before.
	oldName, newName := "", filepath.Base(m.to)
	var some protocol.DocumentURI
	for _, uri := range inside {
		if name, _ := clauseOf(m.text(uri)); uri.DirPath() == m.from && !isTest(uri) && name != "" && name != "main" {
			if oldName = name; m.inBuild(uri) {
				some = uri
			}
		}
	}
	if oldName != filepath.Base(m.from) || !isValidIdentifier(newName) || newName == "main" || newName == oldName || majorVersion.MatchString(newName) {
		newName = oldName
	}
	if newName != oldName && some != "" {
		fh, err := m.snapshot.ReadFile(m.ctx, some)
		if err != nil {
			return err
		}
		edits := make(map[protocol.DocumentURI][]diff.Edit)
		if err := updatePackageDeclsAndImports(context.WithValue(m.ctx, movesAll{}, true), m.snapshot, fh, PackageName(newName), PackagePath(newPath), edits, true); err != nil {
			return err
		}
		for uri, es := range edits {
			diff.SortEdits(es)
			if m.after[uri], err = diff.ApplyBytes(m.text(uri), slices.Compact(es)); err != nil {
				return err
			}
		}
	}

	// What gopls doesn't know, such as files for other systems.
	isNested := func(p string) bool {
		return slices.ContainsFunc(nested, func(n string) bool { return n != "" && (p == n || strings.HasPrefix(p, n+"/")) })
	}
	renamed := func(p string) (string, bool) {
		rest, ok := strings.CutPrefix(p, oldPath)
		return newPath + rest, ok && (rest == "" || rest[0] == '/') && !isNested(p)
	}
	for _, uri := range slices.Concat(goFiles, asmFiles) {
		src := m.text(uri)
		if after := movedPaths(src, strings.HasSuffix(uri.Path(), ".s"), renamed); !bytes.Equal(after, src) {
			m.after[uri] = after
		}
	}
	for _, uri := range goFiles {
		src := m.text(uri)
		home := uri.DirPath() == m.from && newName != oldName
		if !home && !bytes.Contains(src, []byte(oldPath)) {
			continue
		}
		file, err := parser.ParseFile(token.NewFileSet(), "", src, parser.ImportsOnly|parser.ParseComments)
		if file == nil || err != nil && len(file.Imports) == 0 {
			continue
		}
		var edits []diff.Edit
		replace := func(n ast.Node, text string) {
			edits = append(edits, diff.Edit{Start: int(n.Pos() - file.FileStart), End: int(n.End() - file.FileStart), New: text})
		}
		if home && (file.Name.Name == oldName || file.Name.Name == oldName+"_test") {
			replace(file.Name, newName+strings.TrimPrefix(file.Name.Name, oldName))
		}
		if home && file.Doc != nil {
			first := file.Doc.List[0]
			for _, start := range []string{"// Package ", "/*\nPackage ", "/* Package "} {
				if rest, ok := strings.CutPrefix(first.Text, start+oldName); ok && (rest == "" || strings.ContainsRune(" \n.,:", rune(rest[0]))) {
					at := int(first.Pos()-file.FileStart) + len(start)
					edits = append(edits, diff.Edit{Start: at, End: at + len(oldName), New: newName})
				}
			}
		}
		for _, imp := range file.Imports {
			p := string(metadata.UnquoteImportPath(imp))
			to, ok := renamed(p)
			if !ok {
				continue
			}
			text := strconv.Quote(to)
			if p == oldPath && newName != oldName && imp.Name == nil {
				text = oldName + " " + text // the code below uses that name
			}
			replace(imp.Path, text)
		}
		if len(edits) == 0 {
			continue
		}
		diff.SortEdits(edits)
		if m.after[uri], err = diff.ApplyBytes(src, edits); err != nil {
			return err
		}
	}
	if newRoot != root {
		needs := make(map[string]bool) // folders of modules that use the packages
		for uri := range m.after {
			if strings.HasSuffix(uri.Path(), ".go") && m.moved(uri.Path()) == uri.Path() && bytes.Contains(m.text(uri), []byte(newPath)) {
				if user, _ := m.module(uri.DirPath()); user != newRoot && user != "" {
					needs[user] = true
				}
			}
		}
		if err := m.requirements(m.snapshot, inside, newRoot); err != nil {
			return err
		}
		if err := m.others(func(uri protocol.DocumentURI, _ []byte) bool { return slices.Contains(inside, uri) }, func(other *cache.Snapshot) error {
			return m.requirements(other, inside, newRoot)
		}); err != nil {
			return err
		}
		for _, user := range slices.Sorted(maps.Keys(needs)) {
			if err := m.requireLocal(user, newRoot); err != nil {
				return err
			}
		}
	}
	for _, uri := range inside {
		if importsC(m.text(uri)) {
			return nil // the C files can't be shown to the compiler at their new place
		}
	}
	unseen := []string{"matching files", "missing function body"}
	if newRoot != root {
		unseen = append(unseen, "not included in a workspace module") // it is not loaded with this one
	}
	return m.verify(inside, unseen...)
}

// movesAll in a context tells gopls not to look for imports of internal packages that are not
// allowed: it doesn't see that the importer moves too. Compiling the result finds those.
type movesAll struct{}

var majorVersion = regexp.MustCompile(`^v[0-9]+$`)

func clauseOf(src []byte) (string, *ast.File) {
	file, _ := parser.ParseFile(token.NewFileSet(), "", src, parser.PackageClauseOnly|parser.ParseComments)
	if file == nil || file.Name == nil {
		return "", nil
	}
	return file.Name.Name, file
}

func importsC(src []byte) bool {
	file, _ := parser.ParseFile(token.NewFileSet(), "", src, parser.ImportsOnly)
	return file != nil && slices.ContainsFunc(file.Imports, func(i *ast.ImportSpec) bool { return i.Path.Value == `"C"` })
}

func (m *mover) inBuild(uri protocol.DocumentURI) bool {
	mps, err := m.snapshot.MetadataForFile(m.ctx, uri, false)
	return err == nil && len(mps) > 0
}

// modFile mends the relative paths in a go.mod or go.work file.
func (m *mover) modFile(uri protocol.DocumentURI) error {
	src := m.text(uri)
	dir := uri.DirPath()
	lines := strings.SplitAfter(string(src), "\n")
	changed := false
	mend := func(p string, line *modfile.Line) {
		if line == nil || p != "." && p != ".." && !strings.HasPrefix(p, "./") && !strings.HasPrefix(p, "../") {
			return
		}
		target := filepath.Join(dir, filepath.FromSlash(p))
		rel, err := filepath.Rel(m.moved(dir), m.moved(target))
		if before, err2 := filepath.Rel(dir, target); err != nil || err2 != nil || rel == before {
			return
		}
		if rel = filepath.ToSlash(rel); rel != "." && !strings.HasPrefix(rel, "../") && rel != ".." {
			rel = "./" + rel
		}
		l := &lines[line.Start.Line-1]
		if i := strings.LastIndex(*l, p); i >= 0 {
			*l = (*l)[:i] + rel + (*l)[i+len(p):]
			changed = true
		}
	}
	if strings.HasSuffix(uri.Path(), "go.mod") {
		f, err := modfile.ParseLax(uri.Path(), src, nil)
		if err != nil {
			return err
		}
		if len(f.Replace) == 0 && bytes.Contains(src, []byte("replace")) {
			if f, err = modfile.Parse(uri.Path(), src, nil); err != nil {
				return err
			}
		}
		for _, r := range f.Replace {
			mend(r.New.Path, r.Syntax)
		}
	} else {
		f, err := modfile.ParseWork(uri.Path(), src, nil)
		if err != nil {
			return err
		}
		for _, u := range f.Use {
			mend(u.Path, u.Syntax)
		}
		for _, r := range f.Replace {
			mend(r.New.Path, r.Syntax)
		}
	}
	if changed {
		m.after[uri] = []byte(strings.Join(lines, ""))
	}
	return nil
}

// verify refuses the move if the project would not compile after it.
func (m *mover) verify(moving []protocol.DocumentURI, unseen ...string) error {
	contents := maps.Clone(m.after)
	for _, uri := range moving {
		src := m.text(uri)
		name, _ := clauseOf(src)
		contents[protocol.URIFromPath(m.moved(uri.Path()))] = src
		// To go and gopls, a file that no build has is as good as none.
		contents[uri] = []byte("//go:build ignore\n\npackage " + name + "\n")
	}
	err := verify(m.ctx, m.snapshot, contents)
	if err != nil && slices.ContainsFunc(unseen, func(s string) bool { return strings.Contains(err.Error(), s) }) {
		return nil
	}
	return err
}

// file moves one file. In another folder it belongs to another package, so uses of what it
// declares, and its own uses of what stays behind, get another qualifier.
func (m *mover) file() error {
	uri, dest := protocol.URIFromPath(m.from), protocol.URIFromPath(m.to)
	if !strings.HasSuffix(m.to, ".go") {
		return fmt.Errorf("%s would no longer be a Go file", m.show(uri))
	}
	name, file := clauseOf(m.text(uri))
	if file == nil {
		return nil
	}
	moving := []protocol.DocumentURI{uri}
	done := make(map[protocol.DocumentURI]bool)
	known := false
	in := func(snapshot *cache.Snapshot) error {
		here := &mover{changeSet: newChangeSet(m.ctx, snapshot), from: m.from, to: m.to, after: m.after, mods: m.mods}
		if !here.inBuild(uri) {
			return nil
		}
		known = true
		if uri.Dir() != dest.Dir() {
			if err := here.relocate(uri, dest, m.packageAt(dest, name), done); err != nil {
				return err
			}
			if err := here.crossing(snapshot, uri, dest); err != nil {
				return err
			}
		}
		// The files that stay have to do without it.
		siblings, _ := filepath.Glob(filepath.Join(uri.DirPath(), "*.go"))
		for _, p := range siblings {
			if u := protocol.URIFromPath(p); u != uri && here.inBuild(u) {
				if _, ok := here.after[u]; !ok {
					here.after[u] = here.text(u)
				}
			}
		}
		return here.verify(moving)
	}
	if err := in(m.snapshot); err != nil {
		return err
	}
	wanted := func(_ protocol.DocumentURI, src []byte) bool {
		// A file of the same package, or one that imports it.
		return bytes.Contains(src, []byte("package "+name)) || bytes.Contains(src, []byte("/"+filepath.Base(filepath.Dir(m.from))+`"`))
	}
	if err := m.others(wanted, in); err != nil {
		return err
	}
	if !known && uri.Dir() != dest.Dir() {
		start := int(file.Name.Pos() - file.FileStart)
		src := m.text(uri)
		m.after[uri] = slices.Concat(src[:start], []byte(m.packageAt(dest, name)), src[start+len(name):])
	}
	return nil
}

// relocate rewrites the files of this build that are not done yet for a file that joins another
// package, which gets the given name if it is new.
func (m *mover) relocate(uri, dest protocol.DocumentURI, destName string, done map[protocol.DocumentURI]bool) error {
	f, err := m.changeSet.file(uri)
	if err != nil {
		return err
	}
	scope := f.pkg.Types().Scope()
	oldPath := f.pkg.Types().Path()
	root, modPath := m.module(dest.DirPath())
	if modPath == "" {
		return fmt.Errorf("%s would be in no module", m.show(dest))
	}
	destPath := importPath(root, modPath, dest.DirPath())
	if strings.HasSuffix(destName, "_test") && isTest(dest) {
		destPath += "_test"
	}

	for _, d := range f.pgf.File.Decls {
		if fn, ok := d.(*ast.FuncDecl); ok && fn.Recv == nil && fn.Name.Name == "main" && f.pkg.Types().Name() == "main" && destName != "main" {
			return fmt.Errorf("the program begins with `main`, which has to stay in its package")
		}
		if fn, ok := d.(*ast.FuncDecl); ok && fn.Body == nil {
			return fmt.Errorf("the body of `%s` is outside Go, in assembly or behind a directive, and would stay in the old package", fn.Name.Name)
		}
	}

	// What moves.
	moves := make(map[string]bool)
	declared := func(pos token.Pos) protocol.DocumentURI {
		return protocol.URIFromPath(f.pkg.FileSet().PositionFor(pos, false).Filename)
	}
	for _, name := range scope.Names() {
		moves[name] = declared(scope.Lookup(name).Pos()) == uri
	}
	for _, name := range scope.Names() {
		t, ok := scope.Lookup(name).(*types.TypeName)
		if !ok || t.IsAlias() {
			continue
		}
		named, ok := t.Type().(*types.Named)
		if !ok {
			continue
		}
		for method := range named.Methods() {
			if at := declared(method.Pos()); (at == uri) != moves[name] {
				return fmt.Errorf("the method `%s.%s` is in %s and its type in %s; both have to be in one package", name, method.Name(), m.show(at), m.show(declared(t.Pos())))
			}
		}
	}

	asmFiles, _ := filepath.Glob(filepath.Join(uri.DirPath(), "*.s"))
	for _, p := range asmFiles {
		used := ""
		asmNames(m.text(protocol.URIFromPath(p)), func(n string, _ int) {
			if pkg, member, ok := asmSymbol(n); ok && moves[member] && (pkg == "" || pkg == oldPath) {
				used = member
			}
		})
		if used != "" {
			return fmt.Errorf("the assembly in %s uses `%s` and would stay in the old package", m.show(protocol.URIFromPath(p)), used)
		}
	}

	// Who could notice.
	files := map[protocol.DocumentURI]bool{uri: true}
	all, err := m.snapshot.AllMetadata(m.ctx)
	if err != nil {
		return err
	}
	plain := func(p string) string { return strings.TrimSuffix(p, "_test") }
	for _, mp := range all {
		if mp.IsIntermediateTestVariant() {
			continue
		}
		near := plain(string(mp.PkgPath)) == plain(oldPath) || plain(string(mp.PkgPath)) == plain(destPath)
		if _, imports := mp.DepsByPkgPath[PackagePath(oldPath)]; !near && !imports {
			continue
		}
		for _, u := range mp.CompiledGoFiles {
			if u != uri && !done[u] && strings.HasSuffix(u.Path(), ".go") {
				files[u] = true
			}
		}
	}
	if err := m.load(slices.Sorted(maps.Keys(files))); err != nil {
		return err
	}
	done[uri] = true

	var back, forth string // where the two packages use each other
	for _, u := range slices.Sorted(maps.Keys(files)) {
		g := m.files[u]
		home := g.pkg.Types().Path() // after the move
		if u == uri {
			home = destPath
			if name := g.pgf.File.Name; name.Name != destName {
				g.replace(name.Pos(), name.End(), destName)
			}
		}
		for cur := range g.pgf.Cursor().Preorder((*ast.Ident)(nil)) {
			id := cur.Node().(*ast.Ident)
			obj := g.pkg.TypesInfo().Uses[id]
			if obj == nil || obj.Pkg() == nil || obj.Parent() != obj.Pkg().Scope() {
				continue
			}
			owner := obj.Pkg().Path()
			if owner == oldPath && moves[id.Name] {
				owner = destPath
			} else if u != uri || owner != oldPath && owner != destPath {
				continue // both stay
			}
			start := id.Pos()
			if s, ok := cur.Parent().Node().(*ast.SelectorExpr); ok && s.Sel == id {
				start = s.X.Pos()
			}
			prefix := ""
			switch {
			case owner == home:
				if inner := g.pkg.Types().Scope().Innermost(id.Pos()); start != id.Pos() && inner != nil {
					if _, other := inner.LookupParent(id.Name, id.Pos()); other != nil && other.Parent() != g.pkg.Types().Scope() && other.Parent() != types.Universe {
						return fmt.Errorf("`%s` would mean something else at %s; rename it first", id.Name, m.at(g, id.Pos()))
					}
				}
			case !id.IsExported():
				return fmt.Errorf("%s uses `%s`, which is not exported from %s; rename it first, or move the declarations that belong together with `fixes`", m.at(g, id.Pos()), id.Name, m.show(declared(scope.Lookup(id.Name).Pos())))
			default:
				name := destName
				if owner == oldPath {
					name = f.pkg.Types().Name()
				}
				prefix = g.imported(owner, name, id.Name, id.Pos())
				use := fmt.Sprintf("%s uses `%s`", m.at(g, id.Pos()), id.Name)
				if back == "" && u == uri && owner == oldPath {
					back = use
				}
				if forth == "" && home == oldPath {
					forth = use
				}
			}
			if g.source(start, id.Pos()) != prefix {
				g.replace(start, id.Pos(), prefix)
			}
		}
	}
	if back != "" && forth != "" {
		return fmt.Errorf("the two packages would import each other: %s, and %s", back, forth)
	}
	changes, err := m.changes()
	if err != nil {
		return err
	}
	contents, err := changedFiles(m.ctx, m.snapshot, changes)
	if err != nil {
		return err
	}
	for u := range files {
		done[u] = true
	}
	for u, src := range contents {
		if _, ok := m.after[u]; !ok {
			m.after[u] = src
		}
	}
	return nil
}

// packageAt returns the name of the package that a file from a package called name joins in the
// folder of dest.
func (m *mover) packageAt(dest protocol.DocumentURI, name string) string {
	plain, external := strings.CutSuffix(name, "_test")
	external = external && isTest(dest)
	entries, _ := os.ReadDir(dest.DirPath())
	joins := ""
	for _, e := range entries {
		if !strings.HasSuffix(e.Name(), ".go") {
			continue
		}
		src := m.text(protocol.URIFromPath(filepath.Join(dest.DirPath(), e.Name())))
		there, file := clauseOf(src)
		if file == nil || ignored(file) {
			continue
		}
		if strings.HasSuffix(e.Name(), "_test.go") {
			there = strings.TrimSuffix(there, "_test")
			if joins != "" {
				continue
			}
		}
		joins = there
	}
	if joins == "" {
		joins = plain
		if base := filepath.Base(dest.DirPath()); plain == filepath.Base(filepath.Dir(m.from)) && isValidIdentifier(base) {
			joins = base
		}
	}
	if external {
		joins += "_test"
	}
	return joins
}

func ignored(file *ast.File) bool {
	for _, g := range file.Comments {
		for _, c := range g.List {
			if x, err := constraint.Parse(c.Text); err == nil && c.Pos() < file.Package && !x.Eval(func(tag string) bool { return tag != "ignore" }) {
				return true
			}
		}
	}
	return false
}
