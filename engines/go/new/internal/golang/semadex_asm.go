// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"fmt"
	"go/ast"
	"go/types"
	"io/fs"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"unicode"
	"unicode/utf8"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/util/asm"
	"golang.org/x/tools/internal/diff"
)

// Assembly and directives such as //go:linkname name Go declarations, and neither the type checker
// nor gopls's rename knows. All files count, whatever system they are for.

// walkProject calls do for each file of the project's modules, also for those in test data.
func walkProject(ctx context.Context, snapshot *cache.Snapshot, do func(uri protocol.DocumentURI, name string)) error {
	roots := []string{snapshot.Folder().Path()}
	for _, mod := range snapshot.View().ModFiles() {
		if dir := mod.DirPath(); !slices.ContainsFunc(roots, func(r string) bool { return dir == r || strings.HasPrefix(dir, r+string(filepath.Separator)) }) {
			roots = append(roots, dir)
		}
	}
	for _, root := range roots {
		err := filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
			if err != nil {
				return nil
			}
			name := d.Name()
			if d.IsDir() {
				if p != root && (name == "vendor" || name == "node_modules" || strings.HasPrefix(name, ".")) {
					return filepath.SkipDir
				}
				return ctx.Err()
			}
			do(protocol.URIFromPath(p), name)
			return nil
		})
		if err != nil {
			return err
		}
	}
	return nil
}

// asmNames calls do for each name in an assembly file, also in comments and macros, with its
// offset. Middle dots and division slashes stay as they are.
func asmNames(src []byte, do func(name string, at int)) {
	part := func(r rune) bool {
		return r == '_' || r == '·' || r == '∕' || unicode.IsLetter(r) || unicode.IsDigit(r)
	}
	for at := 0; at < len(src); {
		r, size := utf8.DecodeRune(src[at:])
		if !part(r) {
			at += size
			continue
		}
		start := at
		for at < len(src) {
			if r, size = utf8.DecodeRune(src[at:]); !part(r) {
				break
			}
			at += size
		}
		do(string(src[start:at]), start)
	}
}

// asmSymbol splits a name in assembly into the path of a package, "" for its own, and the rest.
func asmSymbol(name string) (pkg, member string, ok bool) {
	pkg, member, ok = strings.CutLast(name, "·")
	return strings.NewReplacer("·", ".", "∕", "/").Replace(pkg), member, ok
}

var asmStack = regexp.MustCompile(`^[+-][0-9]+\(FP\)`)

// SemadexRenameOutside returns the changes outside of Go code, or in its directives, that renaming
// what is at a range of a Go file needs besides the given ones.
func SemadexRenameOutside(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range, newName string, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	pkg, pgf, err := NarrowestPackageForFile(ctx, snapshot, fh.URI())
	if err != nil {
		return nil, err
	}
	start, end, err := pgf.RangePos(rng)
	if err != nil {
		return nil, err
	}
	cur, ok := pgf.Cursor().FindByPos(start, end)
	if !ok {
		return nil, nil
	}
	id, ok := cur.Node().(*ast.Ident)
	if !ok {
		return nil, nil
	}
	obj := pkg.TypesInfo().ObjectOf(id)
	if obj == nil || obj.Pkg() == nil || obj.Name() == newName {
		return nil, nil
	}
	old, path := obj.Name(), obj.Pkg().Path()
	home := protocol.URIFromPath(pkg.FileSet().PositionFor(obj.Pos(), false).Filename)
	show := newChangeSet(ctx, snapshot).show

	// What may name it, and how.
	var function string // the one whose parameter it is
	var fieldOf []string
	v, isVar := obj.(*types.Var)
	_, isType := obj.(*types.TypeName)
	_, isConst := obj.(*types.Const)
	global := obj.Parent() == obj.Pkg().Scope()
	bodyless := false
	switch {
	case global:
		if _, ok := obj.(*types.Func); ok {
			bodyless = hasNoBody(ctx, snapshot, home, old)
		}
	case isVar && v.IsField():
		for _, name := range obj.Pkg().Scope().Names() {
			if t, ok := obj.Pkg().Scope().Lookup(name).(*types.TypeName); ok {
				if s, ok := t.Type().Underlying().(*types.Struct); ok {
					for f := range s.Fields() {
						if f == v {
							fieldOf = append(fieldOf, name)
						}
					}
				}
			}
		}
		if len(fieldOf) == 0 {
			return nil, nil
		}
	case isVar:
		for c := range cur.Enclosing((*ast.FuncDecl)(nil)) {
			if d := c.Node().(*ast.FuncDecl); d.Body == nil && d.Recv == nil {
				function = d.Name.Name
			}
		}
		if function == "" {
			return nil, nil
		}
	default:
		return nil, nil
	}

	// Each processor can have its own declaration, not all of which get the new name.
	top := old
	if function != "" {
		top = function
	} else if len(fieldOf) > 0 {
		top = fieldOf[0]
	}
	renamed := []protocol.DocumentURI{home}
	for _, ch := range changes {
		if ch.TextDocumentEdit != nil {
			renamed = append(renamed, ch.TextDocumentEdit.TextDocument.URI)
		}
	}
	var decls, others []protocol.DocumentURI
	for _, uri := range declaredIn(ctx, snapshot, home, top) {
		if slices.Contains(renamed, uri) {
			decls = append(decls, uri)
		} else {
			others = append(others, uri)
		}
	}
	var mixed error
	// meant reports whether a file can be built with a declaration that changes.
	meant := func(uri protocol.DocumentURI) bool {
		with := func(d protocol.DocumentURI) bool { return cache.SemadexTogether(ctx, snapshot, uri, d) }
		i := slices.IndexFunc(others, with)
		if i < 0 {
			return true
		}
		if !slices.ContainsFunc(decls, with) {
			return false
		}
		if mixed == nil {
			mixed = fmt.Errorf("%s belongs to the `%s` in %s and to the one in %s, which would keep the old name", show(uri), top, show(decls[0]), show(others[i]))
		}
		return true
	}

	edits := make(map[protocol.DocumentURI][]diff.Edit)
	implemented := false
	var exported string
	visit := func(uri protocol.DocumentURI, name string) {
		own := uri.Dir() == home.Dir()
		isAsm := filepath.Ext(name) == ".s"
		if !isAsm && (!global || !strings.HasSuffix(name, ".go")) || !own && !global {
			return
		}
		f, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return
		}
		src, err := f.Content()
		if err != nil || !bytes.Contains(src, []byte(old)) {
			return
		}
		checked, ours := false, false
		change := func(at int) {
			if !checked {
				checked, ours = true, meant(uri)
			}
			if !ours {
				return
			}
			edits[uri] = append(edits[uri], diff.Edit{Start: at, End: at + len(old), New: newName})
		}
		if !isAsm {
			for at, line := range linesOf(src) {
				for _, d := range []string{"//go:linkname ", "//export "} {
					rest, ok := bytes.CutPrefix(line, []byte(d))
					if !ok {
						continue
					}
					fields := strings.Fields(string(rest))
					if len(fields) == 0 {
						continue
					}
					if own && fields[0] == old {
						if d == "//export " {
							if !meant(uri) {
								continue
							}
							exported = fmt.Sprintf("%s:%d", show(uri), bytes.Count(src[:at], []byte("\n"))+1)
							continue
						}
						implemented = true
						change(at + len(d) + bytes.Index(rest, []byte(old)))
					}
					if len(fields) > 1 && fields[1] == path+"."+old {
						change(at + bytes.LastIndex(line, []byte(fields[1])) + len(path) + 1)
					}
				}
			}
			return
		}
		if function != "" {
			file := asm.Parse(uri, src)
			for _, t := range file.Idents {
				if t.Kind != asm.Text || t.Name != "."+function && t.Name != path+"."+function {
					continue
				}
				lo, hi := file.FunctionRange(t.Offset)
				asmNames(src[lo:hi], func(n string, at int) {
					at += lo
					if (n == old || strings.HasPrefix(n, old+"_")) && asmStack.Match(src[at+len(n):]) {
						change(at)
					}
				})
			}
			return
		}
		asmNames(src, func(n string, at int) {
			end := at + len(n)
			line := src[bytes.LastIndexByte(src[:at], '\n')+1 : at]
			switch p, member, ok := asmSymbol(n); {
			case ok:
				if global && member == old && (p == "" && own || p == path) && !bytes.HasPrefix(src[end:], []byte("<>")) {
					change(end - len(old))
					implemented = implemented || string(bytes.TrimSpace(line)) == "TEXT"
				}
			case !own:
			case isConst && n == "const_"+old:
				change(end - len(old))
			case isType && n == old+"__size":
				change(at)
			case isType:
				if s, ok := obj.Type().Underlying().(*types.Struct); ok {
					for f := range s.Fields() {
						if n == old+"_"+f.Name() {
							change(at)
						}
					}
				}
			case slices.ContainsFunc(fieldOf, func(t string) bool { return n == t+"_"+old }):
				change(end - len(old))
			case n == old && strings.Trim(string(line), " \t/") == "func":
				change(at) // the comment above most assembly functions
			}
		})
	}
	if err := walkProject(ctx, snapshot, visit); err != nil {
		return nil, err
	}
	if mixed != nil {
		return nil, mixed
	}
	if exported != "" {
		return nil, fmt.Errorf("C code knows `%s` by this name, because of the //export comment at %s", old, exported)
	}
	if bodyless && !implemented {
		return nil, fmt.Errorf("the body of `%s` is outside Go, and no assembly file here has `TEXT ·%s`", old, old)
	}
	return outsideChanges(ctx, snapshot, edits)
}

// linesOf iterates over lines with their offsets.
func linesOf(src []byte) func(func(int, []byte) bool) {
	return func(yield func(int, []byte) bool) {
		at := 0
		for line := range bytes.Lines(src) {
			if !yield(at, line) {
				return
			}
			at += len(line)
		}
	}
}

func outsideChanges(ctx context.Context, snapshot *cache.Snapshot, edits map[protocol.DocumentURI][]diff.Edit) ([]protocol.DocumentChange, error) {
	out := make(map[protocol.DocumentURI][]protocol.TextEdit)
	for uri, es := range edits {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil, err
		}
		src, err := fh.Content()
		if err != nil {
			return nil, err
		}
		diff.SortEdits(es)
		if out[uri], err = protocol.EditsFromDiffEdits(protocol.NewMapper(uri, src), es); err != nil {
			return nil, err
		}
	}
	return editsToDocChanges(ctx, snapshot, out)
}

// movedPaths returns what a file says after packages got other import paths, in assembly and in
// //go:linkname directives.
func movedPaths(src []byte, isAsm bool, renamed func(path string) (string, bool)) []byte {
	var edits []diff.Edit
	if isAsm {
		asmNames(src, func(n string, at int) {
			if p, member, ok := asmSymbol(n); ok && p != "" {
				if to, ok := renamed(p); ok {
					to = strings.NewReplacer(".", "·", "/", "∕").Replace(to)
					edits = append(edits, diff.Edit{Start: at, End: at + len(n) - len("·"+member), New: to})
				}
			}
		})
	} else if bytes.Contains(src, []byte("//go:linkname ")) {
		for at, line := range linesOf(src) {
			fields := strings.Fields(string(line))
			if len(fields) != 3 || fields[0] != "//go:linkname" {
				continue
			}
			slash := strings.LastIndexByte(fields[2], '/') + 1
			dot := strings.IndexByte(fields[2][slash:], '.')
			if dot < 0 {
				continue
			}
			p := fields[2][:slash+dot]
			if to, ok := renamed(p); ok {
				start := at + bytes.LastIndex(line, []byte(fields[2]))
				edits = append(edits, diff.Edit{Start: start, End: start + len(p), New: to})
			}
		}
	}
	if after, err := diff.ApplyBytes(src, edits); err == nil {
		return after
	}
	return src
}

// hasNoBody reports whether a file declares a function that is implemented elsewhere.
func hasNoBody(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, name string) bool {
	fh, err := snapshot.ReadFile(ctx, uri)
	if err != nil {
		return false
	}
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
	if err != nil {
		return false
	}
	return slices.ContainsFunc(pgf.File.Decls, func(d ast.Decl) bool {
		f, ok := d.(*ast.FuncDecl)
		return ok && f.Recv == nil && f.Name.Name == name && f.Body == nil
	})
}

// SemadexAsmName returns the name of the symbol at a range of an assembly file, without its package.
func SemadexAsmName(fh file.Handle, rng protocol.Range) (*protocol.PrepareRenamePlaceholder, error) {
	src, err := fh.Content()
	if err != nil {
		return nil, err
	}
	m := protocol.NewMapper(fh.URI(), src)
	start, _, err := m.RangeOffsets(rng)
	if err != nil {
		return nil, err
	}
	var found *protocol.PrepareRenamePlaceholder
	asmNames(src, func(n string, at int) {
		if _, member, ok := asmSymbol(n); ok && at <= start && start <= at+len(n) {
			if r, err := m.OffsetRange(at+len(n)-len(member), at+len(n)); err == nil {
				found = &protocol.PrepareRenamePlaceholder{Range: r, Placeholder: member}
			}
		}
	})
	return found, nil
}

// declaredIn returns the files next to one that declare a name, for whatever system they are.
func declaredIn(ctx context.Context, snapshot *cache.Snapshot, home protocol.DocumentURI, name string) []protocol.DocumentURI {
	var out []protocol.DocumentURI
	paths, _ := filepath.Glob(filepath.Join(home.DirPath(), "*.go"))
	for _, p := range paths {
		uri := protocol.URIFromPath(p)
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			continue
		}
		if src, err := fh.Content(); err == nil && bytes.Contains(src, []byte(name)) {
			if _, ok := declarations(src)[name]; ok {
				out = append(out, uri)
			}
		}
	}
	return out
}
