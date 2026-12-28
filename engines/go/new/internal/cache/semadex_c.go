// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"io/fs"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"

	"golang.org/x/sync/errgroup"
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

var cError = regexp.MustCompile(`(?m)^(?:cgo: )?((?:[A-Za-z]:)?\S[^:\n]*\.\w+):(\d+):(?:(\d+):)? (?:(?:fatal )?error: )?(.+)$`)

// notFound is how pkg-config begins, before advice and what else is missing.
var notFound = regexp.MustCompile(`(?m)^Package \S+ was not found in the pkg-config search path`)

// cHeader names the package that the output below it is about.
var cHeader = regexp.MustCompile(`(?m)^# (\S+)$`)

// cErrors reads what the C compiler, or cgo, says about a package.
func cErrors(ctx context.Context, msg string, mp *metadata.Package, source file.Source) (out []*Diagnostic, ok bool) {
	if !SemadexCFailed(mp) || len(mp.GoFiles) == 0 {
		return nil, false
	}
	if strings.HasPrefix(msg, cSilent) && (len(mp.Errors) > 1 || len(mp.DepsErrors) > 0) {
		return nil, true // another one says why
	}
	if of := cHeader.FindAllStringSubmatch(msg, -1); of != nil && !slices.ContainsFunc(of, func(m []string) bool { return m[1] == string(mp.PkgPath) }) {
		// The C code of another package, which tells the details itself if it is one of the project.
		if mp.Module != nil && (of[0][1] == mp.Module.Path || strings.HasPrefix(of[0][1], mp.Module.Path+"/")) {
			return nil, true
		}
		said := msg
		msg = fmt.Sprintf("the C code of %s doesn't compile here", of[0][1])
		if m := cError.FindStringSubmatch(said); m != nil {
			msg += ": " + m[4]
		}
		return []*Diagnostic{{URI: mp.GoFiles[0], Severity: protocol.SeverityError, Source: ListError, Message: msg}}, true
	}
	out = cMessages(ctx, msg, source, mp.LoadDir, filepath.Dir(mp.GoFiles[0].Path()))
	if len(out) == 0 {
		if m := notFound.FindString(msg); m != "" {
			msg = m + "; the packages for development of C libraries have such files"
		}
		out = append(out, &Diagnostic{URI: mp.GoFiles[0], Severity: protocol.SeverityError, Source: ListError, Message: strings.TrimSpace(msg)})
	}
	return out, true
}

// cMessages finds the errors in the output of a C compiler that ran in one of the folders.
func cMessages(ctx context.Context, msg string, source file.Source, dirs ...string) (out []*Diagnostic) {
	for _, m := range cError.FindAllStringSubmatch(msg, -1) {
		if strings.HasPrefix(m[4], "note: ") || strings.HasPrefix(m[4], "warning: ") {
			continue
		}
		for _, dir := range append([]string{""}, dirs...) {
			path := filepath.Join(dir, m[1])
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
	return out
}

// withoutC hides the contents of large C sources from the go command, which would compile them. That
// takes 40 seconds for SQLite, each time with other build tags, and the Go types of the C names come
// from the headers and the comment above import "C" alone. SemadexLargeC checks the hidden ones.
func (s *Snapshot) withoutC(overlay map[string][]byte) map[string][]byte {
	for _, sources := range s.largeC() {
		for _, path := range sources {
			if _, open := overlay[path]; !open {
				if overlay == nil {
					overlay = make(map[string][]byte)
				}
				overlay[path] = []byte("\n")
			}
		}
	}
	return overlay
}

// largeC returns the C sources in folders with much C code, by folder.
func (s *Snapshot) largeC() map[string][]string {
	const much = 500 << 10
	type folder struct {
		sources, others []string
		size            int64
	}
	out := make(map[string][]string)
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
				if !bytes.Contains(all, []byte(filepath.Base(path)+`"`)) {
					out[dir] = append(out[dir], path)
				}
			}
		}
	}
	return out
}

// cChecks remembers what the C compiler said about a source, by its command line.
var cChecks sync.Map // of string to *cCheck

type cCheck struct {
	said  string
	files map[string]string // what it read, and the state of each then
}

func (c *cCheck) current() bool {
	for path, state := range c.files {
		if cState(path) != state {
			return false
		}
	}
	return true
}

func cState(path string) string {
	i, err := os.Stat(path)
	if err != nil {
		return ""
	}
	return fmt.Sprint(i.Size(), i.ModTime().UnixNano())
}

// SemadexLargeC returns the errors in the C sources that are hidden from the go command, and an entry
// without errors for each that is right. The compiler only reads them here and makes no code, which
// takes a fraction of a second for SQLite.
func (s *Snapshot) SemadexLargeC(ctx context.Context) (map[protocol.DocumentURI][]*Diagnostic, error) {
	var mu sync.Mutex
	out := make(map[protocol.DocumentURI][]*Diagnostic)
	var g errgroup.Group
	g.SetLimit(runtime.GOMAXPROCS(0))
	for dir, sources := range s.largeC() {
		commands, err := s.cCommands(ctx, dir)
		if err != nil {
			return nil, err
		}
		for _, path := range sources {
			command := commands[filepath.Ext(path)]
			if command == nil || !slices.Contains(commands["files"], filepath.Base(path)) {
				continue // not in this build
			}
			g.Go(func() error {
				said, err := cSays(ctx, dir, append(slices.Clone(command), filepath.Base(path)))
				if err != nil {
					return err
				}
				mu.Lock()
				defer mu.Unlock()
				uri := protocol.URIFromPath(path)
				out[uri] = append(out[uri], nil...)
				if strings.Contains(said, "_cgo_export.h") {
					return nil // cgo writes that one during a build
				}
				for _, d := range cMessages(ctx, said, s, dir) {
					out[d.URI] = append(out[d.URI], d)
				}
				return nil
			})
		}
	}
	return out, g.Wait()
}

// cCommands returns how the go command would call the compiler in a folder, by the ending of the
// source, and under "files" the names of the sources in the build.
func (s *Snapshot) cCommands(ctx context.Context, dir string) (map[string][]string, error) {
	run := func(verb string, args []string, to any) error {
		inv, cleanup, err := s.GoCommandInvocation(NoNetwork, dir, verb, args)
		if err != nil {
			return err
		}
		defer cleanup()
		if verb == "env" {
			inv.BuildFlags = nil
		}
		stdout, err := s.view.GoCommandRunner().Run(ctx, *inv)
		if err != nil {
			return err
		}
		return json.Unmarshal(stdout.Bytes(), to)
	}
	var env struct{ CC, CXX, CGO_CPPFLAGS, CGO_CFLAGS, CGO_CXXFLAGS, PKG_CONFIG string }
	if err := run("env", []string{"-json", "CC", "CXX", "CGO_CPPFLAGS", "CGO_CFLAGS", "CGO_CXXFLAGS", "PKG_CONFIG"}, &env); err != nil {
		return nil, err
	}
	var p struct{ CFiles, CXXFiles, MFiles, CgoCPPFLAGS, CgoCFLAGS, CgoCXXFLAGS, CgoPkgConfig []string }
	if err := run("list", []string{"-e", "-find", "-json=CFiles,CXXFiles,MFiles,CgoCPPFLAGS,CgoCFLAGS,CgoCXXFLAGS,CgoPkgConfig", "."}, &p); err != nil {
		return nil, err
	}
	shared := append(strings.Fields(env.CGO_CPPFLAGS), p.CgoCPPFLAGS...)
	if len(p.CgoPkgConfig) > 0 {
		cmd := exec.CommandContext(ctx, env.PKG_CONFIG, append([]string{"--cflags", "--"}, p.CgoPkgConfig...)...)
		cmd.Dir, cmd.Env = dir, append(os.Environ(), s.view.Env()...)
		found, err := cmd.Output()
		if err != nil {
			return nil, nil // the go command says so
		}
		shared = append(shared, strings.Fields(string(found))...)
	}
	// One mistake near the top of a large source can lead to so many errors that they take minutes.
	command := func(compiler, user string, flags []string) []string {
		return slices.Concat(strings.Fields(compiler), []string{"-I", "."}, shared, strings.Fields(user), flags, []string{"-w", "-fsyntax-only", "-fmax-errors=20"})
	}
	c, cxx := command(env.CC, env.CGO_CFLAGS, p.CgoCFLAGS), command(env.CXX, env.CGO_CXXFLAGS, p.CgoCXXFLAGS)
	return map[string][]string{
		".c": c, ".m": c, ".cc": cxx, ".cpp": cxx, ".cxx": cxx, ".mm": cxx,
		"files": slices.Concat(p.CFiles, p.CXXFiles, p.MFiles),
	}, nil
}

// cSays runs a C compiler, or remembers what it said about the same files.
func cSays(ctx context.Context, dir string, command []string) (string, error) {
	key := dir + "\n" + strings.Join(command, "\n")
	if c, ok := cChecks.Load(key); ok && c.(*cCheck).current() {
		return c.(*cCheck).said, nil
	}
	deps, err := os.CreateTemp("", "semadex-*.d")
	if err != nil {
		return "", err
	}
	deps.Close()
	defer os.Remove(deps.Name())
	cmd := exec.CommandContext(ctx, command[0], append(slices.Clone(command[1:]), "-MD", "-MF", deps.Name())...)
	cmd.Dir, cmd.Env = dir, append(os.Environ(), "LC_ALL=C")
	said, err := cmd.CombinedOutput()
	if ctx.Err() != nil {
		return "", ctx.Err()
	}
	if exit := (*exec.ExitError)(nil); err != nil && !errors.As(err, &exit) {
		return "", nil // no such compiler; the go command says so
	}
	// `name.o: name.c \`, and then one or more files on each line
	read, _ := os.ReadFile(deps.Name())
	_, list, ok := strings.Cut(string(read), ": ")
	if !ok || strings.Contains(list, `\ `) {
		return string(said), nil // it stopped early, or a name has a space
	}
	c := &cCheck{said: string(said), files: make(map[string]string)}
	for _, name := range strings.Fields(strings.ReplaceAll(strings.ReplaceAll(list, "\\\r\n", " "), "\\\n", " ")) {
		if !filepath.IsAbs(name) {
			name = filepath.Join(dir, name)
		}
		c.files[name] = cState(name)
	}
	cChecks.Store(key, c)
	return c.said, nil
}
