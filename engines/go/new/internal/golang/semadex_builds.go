// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"go/ast"
	"go/parser"
	"go/token"
	"maps"
	"path"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/refactor/satisfy"
)

// SemadexAffected returns a filter for files outside the build that the changes could break: those
// of the same package, or of one that imports it, with the name of a declaration that changed.
// It returns nil if no declaration did.
//
// If methods or interfaces changed, that is each file that imports the package: a type can stop
// implementing an interface where nothing names the method.
func SemadexAffected(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) (func(protocol.DocumentURI, []byte) bool, error) {
	wanted, _, err := semadexAffected(ctx, snapshot, changes)
	return wanted, err
}

// SemadexImplementing is SemadexAffected if methods or interfaces changed, else it returns nil.
func SemadexImplementing(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) (func(protocol.DocumentURI, []byte) bool, error) {
	wanted, methods, err := semadexAffected(ctx, snapshot, changes)
	if !methods {
		wanted = nil
	}
	return wanted, err
}

func semadexAffected(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) (_ func(protocol.DocumentURI, []byte) bool, methods bool, _ error) {
	contents, err := changedFiles(ctx, snapshot, changes)
	if err != nil || contents == nil {
		return nil, false, err
	}
	names := make(map[string]bool)
	owners := make(map[string]bool) // of methods
	dirs := make(map[string]bool)
	paths := make(map[string]bool)
	for uri, after := range contents {
		var before []byte
		if fh, err := snapshot.ReadFile(ctx, uri); err == nil {
			before, _ = fh.Content()
		}
		was, is := declarations(before), declarations(after)
		differs := false
		changed := func(name string) {
			names[base(name)], differs = true, true
			for _, text := range []string{was[name], is[name]} {
				if strings.HasPrefix(text, "func (") || strings.Contains(text, "interface") {
					methods = true
					owner, _, _ := strings.Cut(name, "[")
					owner, _, _ = strings.Cut(owner, ".")
					owners[owner] = true
				}
			}
		}
		for name, text := range was {
			if is[name] != text {
				changed(name)
			}
		}
		for name := range is {
			if _, ok := was[name]; !ok {
				changed(name)
			}
		}
		if !differs {
			continue
		}
		dirs[path.Dir(string(uri))] = true
		if mps, err := snapshot.MetadataForFile(ctx, uri, true); err == nil {
			for _, mp := range mps {
				paths[strconv.Quote(string(mp.PkgPath))] = true
			}
		}
	}
	if len(names) == 0 {
		return nil, false, nil
	}
	word := wordOf(slices.Sorted(maps.Keys(names))...)
	return func(uri protocol.DocumentURI, src []byte) bool {
		has := func(text string) bool { return bytes.Contains(src, []byte(text)) }
		if slices.ContainsFunc(slices.Collect(maps.Keys(paths)), has) {
			return methods || word.Match(src)
		}
		return dirs[path.Dir(string(uri))] && (word.Match(src) || slices.ContainsFunc(slices.Collect(maps.Keys(owners)), has))
	}, methods, nil
}

func base(name string) string { return name[strings.LastIndexByte(name, '.')+1:] }

func wordOf(names ...string) *regexp.Regexp {
	for i, n := range names {
		names[i] = regexp.QuoteMeta(n)
	}
	return regexp.MustCompile(`(?:^|[^\pL\pN_])(?:` + strings.Join(names, "|") + `)(?:[^\pL\pN_]|$)`)
}

// declarations returns what others can use of a file, by name, such as `T.Method`, each with its
// text without comments and bodies.
func declarations(src []byte) map[string]string {
	out := make(map[string]string)
	fset := token.NewFileSet()
	f, _ := parser.ParseFile(fset, "", src, parser.SkipObjectResolution)
	if f == nil {
		return out
	}
	text := func(from, to token.Pos) string {
		tf := fset.File(f.FileStart)
		a, b := tf.Offset(from), tf.Offset(min(to, f.FileEnd))
		return strings.Join(strings.Fields(string(src[a:max(a, b)])), " ")
	}
	fields := func(owner string, list *ast.FieldList) {
		for _, fd := range list.List {
			for _, id := range fd.Names {
				out[owner+"."+id.Name] = text(id.Pos(), id.End()) + " " + text(fd.Type.Pos(), fd.Type.End())
			}
		}
	}
	for _, d := range f.Decls {
		switch d := d.(type) {
		case *ast.FuncDecl:
			name := d.Name.Name
			if d.Recv != nil && len(d.Recv.List) > 0 {
				name = strings.TrimLeft(text(d.Recv.List[0].Type.Pos(), d.Recv.List[0].Type.End()), "*") + "." + name
			} else if name == "init" || name == "_" {
				continue
			}
			out[name] = text(d.Pos(), d.Type.End())
		case *ast.GenDecl:
			for _, s := range d.Specs {
				switch s := s.(type) {
				case *ast.TypeSpec:
					switch t := s.Type.(type) {
					case *ast.StructType:
						out[s.Name.Name] = "struct"
						fields(s.Name.Name, t.Fields)
					case *ast.InterfaceType:
						out[s.Name.Name] = text(s.Pos(), s.End())
						fields(s.Name.Name, t.Methods)
					default:
						out[s.Name.Name] = text(s.Pos(), s.End())
					}
				case *ast.ValueSpec:
					for i, id := range s.Names {
						if id.Name == "_" {
							continue
						}
						out[id.Name] = d.Tok.String()
						if s.Type != nil {
							out[id.Name] += " " + text(s.Type.Pos(), s.Type.End())
						} else if i < len(s.Values) {
							out[id.Name] += " " + text(s.Values[i].Pos(), s.Values[i].End())
						}
					}
				}
			}
		}
	}
	return out
}

// SemadexNamedAt returns the identifier at the place, and a filter for files that have it.
func SemadexNamedAt(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) (string, func(protocol.DocumentURI, []byte) bool) {
	src, err := fh.Content()
	if err != nil {
		return "", nil
	}
	start, _, err := protocol.NewMapper(fh.URI(), src).RangeOffsets(rng)
	if err != nil {
		return "", nil
	}
	part := func(b byte) bool {
		return b == '_' || b >= 0x80 || '0' <= b && b <= '9' || 'a' <= b && b <= 'z' || 'A' <= b && b <= 'Z'
	}
	end := start
	for start > 0 && part(src[start-1]) {
		start--
	}
	for end < len(src) && part(src[end]) {
		end++
	}
	name := string(src[start:end])
	if !token.IsIdentifier(name) {
		return "", nil
	}
	word := wordOf(name)
	return name, func(_ protocol.DocumentURI, src []byte) bool { return word.Match(src) }
}

// semadexElsewhere counts the renames that run in builds for other systems. A project need not be
// whole there, and what the rename means for its interfaces was checked in the usual build.
var semadexElsewhere atomic.Int32

// SemadexRenameElsewhere is Rename for another build of the project.
func SemadexRenameElsewhere(ctx context.Context, snapshot *cache.Snapshot, f file.Handle, rng protocol.Range, newName string) ([]protocol.DocumentChange, error) {
	semadexElsewhere.Add(1)
	defer semadexElsewhere.Add(-1)
	return Rename(ctx, snapshot, f, rng, newName)
}

// semadexSatisfy is satisfy.Finder for a package that may have errors, with which it can panic.
func semadexSatisfy(pkg *cache.Package) map[satisfy.Constraint]bool {
	out := make(map[satisfy.Constraint]bool)
	for _, f := range pkg.Syntax() {
		for _, d := range f.Decls {
			part := *f
			part.Decls = []ast.Decl{d}
			var finder satisfy.Finder
			func() {
				defer func() { recover() }()
				finder.Find(pkg.TypesInfo(), []*ast.File{&part})
			}()
			maps.Copy(out, finder.Result)
		}
	}
	return out
}
