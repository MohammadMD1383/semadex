// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"bytes"
	"context"
	"go/ast"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/tools/go/packages"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// For a package that imports "C", cgo writes a file with the Go types of the C names that the
// package uses. It has to be written again when the C code changes, or the set of names.

// SemadexIsC reports whether a file is in C, or in a language that cgo compiles like it.
func SemadexIsC(path string) bool {
	return slices.Contains([]string{".c", ".h", ".cc", ".cpp", ".cxx", ".hh", ".hpp", ".hxx", ".m", ".mm"}, filepath.Ext(path))
}

// SemadexPreamble returns the comment with C code above import "C", or nil.
func SemadexPreamble(f *ast.File) *ast.CommentGroup {
	for _, d := range f.Decls {
		g, ok := d.(*ast.GenDecl)
		if !ok {
			continue
		}
		for _, s := range g.Specs {
			if s, ok := s.(*ast.ImportSpec); ok && s.Path.Value == `"C"` {
				if s.Doc != nil {
					return s.Doc
				}
				return g.Doc
			}
		}
	}
	return nil
}

// cOf returns the C code in a file and the C names it uses.
func cOf(f *ast.File) []string {
	if !slices.ContainsFunc(f.Imports, func(s *ast.ImportSpec) bool { return s.Path.Value == `"C"` }) {
		return nil
	}
	names := make(map[string]bool)
	ast.Inspect(f, func(n ast.Node) bool {
		if s, ok := n.(*ast.SelectorExpr); ok {
			if x, ok := s.X.(*ast.Ident); ok && x.Name == "C" {
				names[s.Sel.Name] = true
			}
		}
		return true
	})
	out := slices.Sorted(maps.Keys(names))
	if g := SemadexPreamble(f); g != nil {
		for _, c := range g.List {
			out = append(out, c.Text)
		}
	}
	return out
}

// SemadexUsesC reports whether cgo prepares a package, or failed to.
func SemadexUsesC(mp *metadata.Package) bool {
	return SemadexCFailed(mp) ||
		slices.ContainsFunc(mp.CompiledGoFiles, func(uri protocol.DocumentURI) bool { return filepath.Ext(uri.Path()) == "" })
}

const cSilent = "go list failed to return CompiledGoFiles"

// SemadexCFailed reports whether cgo could not prepare a package. Its C names are unknown then.
func SemadexCFailed(mp *metadata.Package) bool {
	return len(mp.CompiledGoFiles) == 0 && len(mp.GoFiles) > 0 ||
		slices.ContainsFunc(mp.Errors, func(e packages.Error) bool { return strings.HasPrefix(e.Msg, cSilent) })
}

// cChanged returns the packages that a change to a file asks cgo to prepare again.
func (s *Snapshot) cChanged(uri protocol.DocumentURI) (ids []PackageID) {
	inC := SemadexIsC(uri.Path())
	for id, mp := range s.meta.Packages {
		if inC && SemadexUsesC(mp) && (s.view.typ == GoPackagesDriverView || mp.Module == nil || mp.Module.Main || mp.Module.Replace != nil) ||
			!inC && SemadexCFailed(mp) && slices.Contains(mp.GoFiles, uri) {
			ids = append(ids, id)
		}
	}
	return ids
}

var cError = regexp.MustCompile(`(?m)^(?:cgo: )?(\S[^:\n]*\.\w+):(\d+):(?:(\d+):)? (?:(?:fatal )?error: )?(.+)$`)

// cErrors reads what the C compiler, or cgo, says about a package.
func cErrors(ctx context.Context, msg string, mp *metadata.Package, source file.Source) (out []*Diagnostic, ok bool) {
	if !SemadexCFailed(mp) || len(mp.GoFiles) == 0 {
		return nil, false
	}
	if strings.HasPrefix(msg, cSilent) && len(mp.Errors) > 1 {
		return nil, true // another one says why
	}
	dir := filepath.Dir(mp.GoFiles[0].Path())
	for _, m := range cError.FindAllStringSubmatch(msg, -1) {
		if strings.HasPrefix(m[4], "note: ") || strings.HasPrefix(m[4], "warning: ") {
			continue
		}
		for _, path := range []string{m[1], filepath.Join(mp.LoadDir, m[1]), filepath.Join(dir, m[1])} {
			if !filepath.IsAbs(path) {
				continue
			}
			fh, err := source.ReadFile(ctx, protocol.URIFromPath(path))
			if err != nil {
				continue
			}
			content, err := fh.Content()
			if err != nil {
				continue
			}
			line, _ := strconv.Atoi(m[2])
			column, _ := strconv.Atoi(m[3])
			posn, err := protocol.NewMapper(fh.URI(), content).LineCol8Position(line, max(column, 1))
			if err != nil {
				posn = protocol.Position{Line: uint32(max(line-1, 0))}
			}
			out = append(out, &Diagnostic{
				URI: fh.URI(), Range: protocol.Range{Start: posn, End: posn},
				Severity: protocol.SeverityError, Source: ListError, Message: m[4],
			})
			break
		}
	}
	if len(out) == 0 {
		out = append(out, &Diagnostic{URI: mp.GoFiles[0], Severity: protocol.SeverityError, Source: ListError, Message: strings.TrimSpace(msg)})
	}
	return out, true
}

// withoutC hides the contents of large C sources from the go command, which would compile them. That
// takes 40 seconds for SQLite, each time with other build tags, and the Go types of the C names come
// from the headers and the comment above import "C" alone. Errors in the hidden sources are left to
// the real build.
func (s *Snapshot) withoutC(overlay map[string][]byte) map[string][]byte {
	const much = 500 << 10
	type folder struct {
		sources, others []string
		size            int64
	}
	for mod := range s.view.workspaceModFiles.All() {
		folders := make(map[string]*folder)
		filepath.WalkDir(mod.DirPath(), func(path string, d fs.DirEntry, err error) error {
			if err != nil {
				return nil
			}
			name := d.Name()
			if d.IsDir() {
				if path != mod.DirPath() && (name == "node_modules" || strings.HasPrefix(name, ".")) {
					return fs.SkipDir
				}
				return nil
			}
			if !SemadexIsC(name) {
				return nil
			}
			dir := filepath.Dir(path)
			if folders[dir] == nil {
				folders[dir] = new(folder)
			}
			f := folders[dir]
			if i, err := d.Info(); err == nil && filepath.Ext(name)[1] != 'h' {
				f.sources = append(f.sources, path)
				f.size += i.Size()
			}
			if i, err := d.Info(); err == nil && i.Size() < much {
				f.others = append(f.others, path)
			}
			return nil
		})
		for dir, f := range folders {
			if f.size < much {
				continue
			}
			files, _ := filepath.Glob(filepath.Join(dir, "*.go"))
			var all []byte
			for _, path := range append(files, f.others...) {
				b, _ := os.ReadFile(path)
				all = append(all, b...)
			}
			if !importsC.Match(all) {
				continue
			}
			for _, path := range f.sources {
				// Some are included by others.
				if _, open := overlay[path]; !open && !bytes.Contains(all, []byte(filepath.Base(path)+`"`)) {
					if overlay == nil {
						overlay = make(map[string][]byte)
					}
					overlay[path] = []byte("\n")
				}
			}
		}
	}
	return overlay
}
