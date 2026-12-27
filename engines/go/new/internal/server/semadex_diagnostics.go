// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/build"
	"go/token"
	"io/fs"
	"maps"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"runtime/debug"
	"slices"
	"strings"
	"time"

	"golang.org/x/mod/modfile"
	"golang.org/x/sync/errgroup"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/mod"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/work"
	"golang.org/x/tools/internal/imports"
	"golang.org/x/tools/internal/jsonrpc2"
	"golang.org/x/tools/internal/moremaps"
)

// checkBatch is how many packages a whole-project check holds in memory at a time.
const checkBatch = 64

// idleAfter is how long the engine must be unused before it returns memory to the system.
const idleAfter = 3 * time.Second

// ReleaseWhenIdle gives free memory back to the system once no message came for a while.
func ReleaseWhenIdle(next jsonrpc2.Handler) jsonrpc2.Handler {
	idle := time.AfterFunc(idleAfter, debug.FreeOSMemory)
	return func(ctx context.Context, reply jsonrpc2.Replier, req jsonrpc2.Request) (returned error) {
		idle.Reset(idleAfter)
		replied := false
		if _, ok := req.(*jsonrpc2.Call); ok {
			// A mistake here fails this question, not the engine with all it has loaded. Notifications change
			// what it knows, so after a failure there it has to start again.
			defer func() {
				if r := recover(); r != nil {
					if replied {
						panic(r)
					}
					fmt.Fprintf(os.Stderr, "panic in %s: %v\n%s\n", req.Method(), r, debug.Stack())
					returned = reply(ctx, nil, jsonrpc2.NewError(-32603, fmt.Sprintf("the Go engine has a bug that shows here: %v, at %s", r, failedAt())))
				}
			}()
		}
		return next(ctx, func(ctx context.Context, result any, err error) error {
			idle.Reset(idleAfter)
			replied = true
			return reply(ctx, result, err)
		}, req)
	}
}

// failedAt returns the function and line that a panic comes from.
func failedAt() string {
	pcs := make([]uintptr, 50)
	frames := runtime.CallersFrames(pcs[:runtime.Callers(3, pcs)])
	for {
		f, more := frames.Next()
		if !strings.HasPrefix(f.Function, "runtime.") && f.Function != "" {
			return fmt.Sprintf("%s:%d", filepath.Base(f.File), f.Line)
		}
		if !more {
			return "an unknown place"
		}
	}
}

// fileDiagnosticsOf reports the problems of one file.
//
// Type errors come from the narrowest package with the file. Analyzers run on the widest, which
// has its tests too: they would otherwise call a function unused that only a test uses.
func (s *server) fileDiagnosticsOf(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle) ([]*cache.Diagnostic, error) {
	uri := fh.URI()
	switch snapshot.FileKind(fh) {
	case file.Go:
	case file.Mod, file.Work:
		all, err := moduleDiagnostics(ctx, snapshot)
		return all[uri], err
	case file.Tmpl:
		t, err := golang.SemadexTemplatesOf(ctx, snapshot)
		if err != nil {
			return nil, err
		}
		return t.Problems[uri], nil
	default:
		if !cache.SemadexIsC(uri.Path()) {
			return nil, nil
		}
		all := make(diagMap)
		if err := diagnoseC(ctx, snapshot, all); err != nil {
			return nil, err
		}
		if _, ok := all[uri]; !ok {
			return []*cache.Diagnostic{{URI: uri, Severity: protocol.SeverityInformation, Source: cache.ListError, Message: "not in the build, so it was not checked"}}, nil
		}
		return all[uri], nil
	}
	mps, err := snapshot.MetadataForFile(ctx, uri, true)
	if err != nil {
		return nil, err
	}
	s.reportLoadError(ctx, snapshot)
	if len(mps) == 0 {
		orphans, err := s.session.OrphanedFileDiagnostics(ctx)
		if err != nil || !hasConstraint(ctx, snapshot, fh) {
			return orphans[uri], err
		}
		return outsideBuild(ctx, snapshot, fh, nil, false)
	}
	types, err := snapshot.PackageDiagnostics(ctx, mps[0].ID)
	if err != nil {
		return nil, err
	}
	widest := mps[len(mps)-1]
	analyze := map[metadata.PackageID]*metadata.Package{widest.ID: widest}
	if snapshot.SemadexAssumesC(ctx, widest.ID) {
		analyze = nil
	}
	analysis, err := golang.Analyze(ctx, snapshot, analyze, nil)
	if err != nil {
		return nil, err
	}
	if ownLibrary(snapshot.View().Root().Path(), uri.Path()) {
		return onlySyntax(types[uri]), nil
	}
	if syntaxErrors(mps[0], types) {
		types[uri] = onlySyntax(types[uri])
	}
	badImport(mps[0], types)
	oneFolder(ctx, snapshot, types)
	if cache.SemadexCFailed(mps[0]) {
		types[uri] = withoutC(types[uri])
	}
	types[uri] = missingFolder(ctx, snapshot, withoutGuesses(ctx, snapshot, mps[0], types[uri]))
	templates, err := golang.SemadexTemplatesOf(ctx, snapshot)
	if err != nil {
		return nil, err
	}
	ds := advice(ctx, snapshot, uri, append(golang.CombineDiagnostics(types[uri], unlessTorn(types[uri], analysis[uri])), templates.Problems[uri]...))
	if rel, err := filepath.Rel(snapshot.View().Root().Path(), uri.Path()); err == nil && mps[0].Name == "main" && ignoredByGo(rel) {
		// A folder of samples, each a program of its own.
		ds = slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
			return d.Code == "DuplicateDecl" || d.Source == cache.ListError
		})
	}
	if metadata.IsCommandLineArguments(mps[0].ID) {
		alone := !slices.ContainsFunc(ds, func(d *cache.Diagnostic) bool { return d.Code == "UndeclaredName" })
		return outsideBuild(ctx, snapshot, fh, ds, alone)
	}
	if len(snapshot.View().EnvOverlay()) > 0 {
		ds = withoutClashes(ctx, snapshot, mps[0], slices.DeleteFunc(slices.Clone(ds), onPurpose))
	}
	if !snapshot.SemadexNamed(ctx, uri) || snapshot.SemadexIncomplete(ctx) {
		ds = slices.DeleteFunc(slices.Clone(ds), missing)
	}
	return noC(ctx, snapshot, uri, withoutUnknownC(ctx, snapshot, mps[0], ds))
}

// noC says it when nothing is known of the C names in a file.
func noC(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, ds []*cache.Diagnostic) ([]*cache.Diagnostic, error) {
	if !snapshot.SemadexNoC(ctx, uri) {
		return ds, nil
	}
	fh, err := snapshot.ReadFile(ctx, uri)
	if err != nil {
		return nil, err
	}
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
	if err != nil {
		return nil, err
	}
	rng, err := pgf.NodeRange(pgf.File.Name)
	if err != nil {
		return nil, err
	}
	return append(slices.Clone(ds), &cache.Diagnostic{URI: uri, Range: rng, Severity: protocol.SeverityInformation, Source: cache.ListError,
		Message: "its C names need a C compiler for that system, so what depends on them was not checked"}), nil
}

// pulledDiagnostics finds what the client was told when it asked. The server only remembers what it
// sent by itself.
func (s *server) pulledDiagnostics(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, pd protocol.Diagnostic) []*cache.Diagnostic {
	fh, err := snapshot.ReadFile(ctx, uri)
	if err != nil {
		return nil
	}
	ds, err := s.fileDiagnosticsOf(ctx, snapshot, fh)
	if err != nil {
		return nil
	}
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
		return pd.MessageString() != strings.TrimSpace(d.Message) || protocol.CompareRange(pd.Range, d.Range) != 0 || pd.Source != string(d.Source)
	})
}

// advice leaves out advice on generated files: nobody can follow it there.
func advice(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI, ds []*cache.Diagnostic) []*cache.Diagnostic {
	isError := func(d *cache.Diagnostic) bool { return d.Severity == protocol.SeverityError }
	if len(ds) == 0 || !slices.ContainsFunc(ds, func(d *cache.Diagnostic) bool { return !isError(d) }) || !golang.IsGenerated(ctx, snapshot, uri) {
		return ds
	}
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool { return !isError(d) })
}

// buildConstraint returns the //go:build line of a file, or "".
func buildConstraint(pgf *parsego.File) string {
	for _, g := range pgf.File.Comments {
		for _, c := range g.List {
			if strings.HasPrefix(c.Text, "//go:build ") && c.Pos() < pgf.File.Package {
				return c.Text
			}
		}
	}
	return ""
}

func hasConstraint(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle) bool {
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Header)
	return err == nil && buildConstraint(pgf) != ""
}

// outsideBuild says that a file belongs to no package of the build, mostly because of a build tag.
// Without its neighbours, or if ds shows that it needs them, only its syntax can be judged.
func outsideBuild(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, ds []*cache.Diagnostic, alone bool) ([]*cache.Diagnostic, error) {
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
	if err != nil {
		return nil, err
	}
	msg := "not in the build"
	if len(snapshot.View().EnvOverlay()) > 0 {
		msg = "needs a C compiler for its system"
	}
	if c := buildConstraint(pgf); c != "" {
		msg += " because of `" + c + "`"
	}
	if !alone {
		msg += ", so only its syntax was checked"
		ds = nil
		for _, e := range pgf.ParseErr {
			pos := pgf.Tok.Pos(min(max(e.Pos.Offset, 0), pgf.Tok.Size()))
			rng, err := pgf.PosRange(pos, pos)
			if err != nil {
				return nil, err
			}
			ds = append(ds, &cache.Diagnostic{URI: fh.URI(), Range: rng, Severity: protocol.SeverityError, Source: cache.ParseError, Message: e.Msg})
		}
	}
	rng, err := pgf.NodeRange(pgf.File.Name)
	if err != nil {
		return nil, err
	}
	return append(ds, &cache.Diagnostic{URI: fh.URI(), Range: rng, Severity: protocol.SeverityInformation, Source: cache.ListError, Message: msg}), nil
}

// moduleDiagnostics reports the problems of go.mod and go.work files.
func moduleDiagnostics(ctx context.Context, snapshot *cache.Snapshot) (diagMap, error) {
	all := make(diagMap)
	for _, f := range []func(context.Context, *cache.Snapshot) (map[protocol.DocumentURI][]*cache.Diagnostic, error){
		work.Diagnostics, mod.ParseDiagnostics,
	} {
		found, err := f(ctx, snapshot)
		if err != nil {
			return nil, err
		}
		for uri, ds := range found {
			all[uri] = append(all[uri], ds...)
		}
	}
	snapshot.AwaitInitialized(ctx)
	if e := snapshot.InitializationError(); e != nil {
		for uri, ds := range e.Diagnostics {
			for _, d := range ds {
				if _, said, ok := strings.Cut(d.Message, ": stderr: "); ok {
					here := *d
					here.Message = strings.TrimPrefix(strings.TrimSpace(said), "go: ")
					d = &here
				}
				same := func(o *cache.Diagnostic) bool { return o.Range == d.Range && o.Message == d.Message }
				if !slices.ContainsFunc(all[uri], same) {
					all[uri] = append(all[uri], d)
				}
			}
		}
	}
	return all, nil
}

// reportLoadError tells the user when the project could not be read completely, because errors
// in its files may then be wrong.
func (s *server) reportLoadError(ctx context.Context, snapshot *cache.Snapshot) {
	e := snapshot.InitializationError()
	msg := ""
	if e != nil && !errors.Is(e.MainError, cache.ErrKeptOut) {
		msg = strings.TrimSpace(e.MainError.Error())
	}
	s.loadErrorMu.Lock()
	defer s.loadErrorMu.Unlock()
	if msg != s.loadError && msg != "" {
		showMessage(ctx, s.client, protocol.Warning, "The project did not load completely: "+msg)
	}
	s.loadError = msg
}

// usualViews returns the views without those that a question about a file can have brought: for other
// systems and build tags, and for modules in folders that Go ignores, such as _examples.
func (s *server) usualViews() []*cache.View {
	all := s.session.Views()
	views := slices.DeleteFunc(slices.Clone(all), func(v *cache.View) bool {
		return slices.ContainsFunc(all, func(o *cache.View) bool {
			rel, err := filepath.Rel(o.Root().Path(), filepath.Join(v.Root().Path(), "go.mod"))
			return err == nil && filepath.IsLocal(rel) && ignoredByGo(rel)
		})
	})
	if usual := slices.DeleteFunc(slices.Clone(views), func(v *cache.View) bool { return len(v.EnvOverlay()) > 0 }); len(usual) > 0 {
		return usual
	}
	return views
}

// DiagnosticWorkspace implements workspace/diagnostic: every file of every package of the
// workspace, those without problems included.
func (s *server) DiagnosticWorkspace(ctx context.Context, params *protocol.WorkspaceDiagnosticParams) (*protocol.WorkspaceDiagnosticReport, error) {
	jsonrpc2.Async(ctx)

	all := make(diagMap)
	views := s.usualViews()
	for _, v := range views {
		snapshot, release, err := v.Snapshot()
		if err != nil {
			continue // shutting down
		}
		err = s.diagnoseAll(ctx, snapshot, all)
		release()
		if err != nil {
			return nil, err
		}
		modules, err := s.session.SemadexOtherModules(ctx, v, views)
		if err != nil {
			return nil, err
		}
		if err := s.diagnoseModules(ctx, modules, all); err != nil {
			return nil, err
		}
	}
	report := &protocol.WorkspaceDiagnosticReport{Items: []protocol.WorkspaceDocumentDiagnosticReport{}}
	for uri, ds := range moremaps.Sorted(all) {
		report.Items = append(report.Items, protocol.WorkspaceDocumentDiagnosticReport{
			Value: protocol.WorkspaceFullDocumentDiagnosticReport{
				URI: uri,
				FullDocumentDiagnosticReport: protocol.FullDocumentDiagnosticReport{
					Kind:  string(protocol.DiagnosticFull),
					Items: cache.ToProtocolDiagnostics(ds...),
				},
			},
		})
	}
	// Go ignores some folders, often with code that is broken on purpose.
	for _, uri := range s.ignoredFiles(ctx, views) {
		if _, done := all[uri]; !done {
			report.Items = append(report.Items, protocol.WorkspaceDocumentDiagnosticReport{
				Value: protocol.WorkspaceUnchangedDocumentDiagnosticReport{
					URI:                               uri,
					UnchangedDocumentDiagnosticReport: protocol.UnchangedDocumentDiagnosticReport{Kind: string(protocol.DiagnosticUnchanged)},
				},
			})
		}
	}
	return report, nil
}

// diagnoseModules checks some modules at the same time: for a small one, most of the time goes by with
// waiting for the go command. The memory for a large one would not do twice.
func (s *server) diagnoseModules(ctx context.Context, modules []*cache.SemadexBuild, all diagMap) error {
	small := max(memoryLimit/4, machineMemory()/8)
	found := make([]diagMap, len(modules))
	g, each := errgroup.WithContext(ctx)
	done := make(chan struct{}, len(modules))
	running := 0
	for i, m := range modules {
		for running > 0 && (running > runtime.GOMAXPROCS(0)/2 || liveHeap() > small) {
			<-done
			running--
		}
		if each.Err() != nil {
			break
		}
		running++
		g.Go(func() error {
			defer func() { done <- struct{}{} }()
			// Together, the files of hundreds of modules would take more memory than the largest one.
			defer s.session.SemadexForget(m.Module)
			found[i] = make(diagMap)
			return s.session.SemadexIn(each, m, func(snapshot *cache.Snapshot) error { return s.diagnoseAll(each, snapshot, found[i]) })
		})
	}
	if err := g.Wait(); err != nil {
		return err
	}
	for _, part := range found {
		for uri, ds := range part {
			have := all[uri]
			for _, d := range ds {
				if !slices.ContainsFunc(have, func(o *cache.Diagnostic) bool { return o.Range == d.Range && o.Message == d.Message }) {
					have = append(have, d)
				}
			}
			all[uri] = have
		}
	}
	return ctx.Err()
}

func (s *server) diagnoseAll(ctx context.Context, snapshot *cache.Snapshot, all diagMap) error {
	if err := s.diagnoseWorkspace(ctx, snapshot, all); err != nil {
		return err
	}
	if nothing, err := diagnoseUnloaded(ctx, snapshot, all); nothing || err != nil {
		return err
	}
	if err := diagnoseC(ctx, snapshot, all); err != nil {
		return err
	}
	return s.diagnoseOtherBuilds(ctx, snapshot, all)
}

// diagnoseUnloaded deals with a project of which the go command loads nothing, such as when go.mod has
// to be tidied first. One error says so, and the files have their syntax checked. To load them one by
// one, as for a question about a single file, would take minutes and gigabytes.
func diagnoseUnloaded(ctx context.Context, snapshot *cache.Snapshot, all diagMap) (bool, error) {
	mps, err := snapshot.WorkspaceMetadata(ctx)
	failed := snapshot.InitializationError()
	mods := slices.DeleteFunc(snapshot.View().SemadexModFiles(), func(uri protocol.DocumentURI) bool {
		return filepath.Base(uri.Path()) == "go.sum" || !exists(uri.Path())
	})
	if err != nil || len(mps) > 0 || failed == nil || len(mods) == 0 {
		return false, err
	}
	if !errors.Is(failed.MainError, cache.ErrKeptOut) && !slices.ContainsFunc(mods, func(uri protocol.DocumentURI) bool {
		return slices.ContainsFunc(all[uri], func(d *cache.Diagnostic) bool { return d.Severity == protocol.SeverityError })
	}) {
		all[mods[0]] = append(all[mods[0]], &cache.Diagnostic{
			URI: mods[0], Severity: protocol.SeverityError, Source: cache.ListError,
			Message: "the go command loads nothing of this project: " + strings.TrimSpace(failed.MainError.Error()),
		})
	}
	root := snapshot.View().Root().Path()
	return true, filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || ctx.Err() != nil {
			return ctx.Err()
		}
		if d.IsDir() {
			name := d.Name()
			mod := filepath.Join(path, "go.mod")
			if path != root && (name == "vendor" || name == "node_modules" || ignoredByGo(name) || exists(mod) && !slices.Contains(mods, protocol.URIFromPath(mod))) {
				return filepath.SkipDir
			}
			return nil
		}
		uri := protocol.URIFromPath(path)
		if _, done := all[uri]; done || !strings.HasSuffix(path, ".go") {
			return nil
		}
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil
		}
		ds, err := outsideBuild(ctx, snapshot, fh, nil, false)
		all[uri] = onlySyntax(ds)
		return err
	})
}

// diagnoseC reports on the C files that belong to packages.
func diagnoseC(ctx context.Context, snapshot *cache.Snapshot, all diagMap) error {
	mps, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return err
	}
	found := make(diagMap)
	var failed []metadata.PackageID
	for _, mp := range mps {
		if !cache.SemadexUsesC(mp) {
			continue
		}
		for _, uri := range mp.OtherFiles {
			if cache.SemadexIsC(uri.Path()) {
				found[uri] = nil
			}
		}
		if cache.SemadexCFailed(mp) {
			failed = append(failed, mp.ID)
		}
	}
	types, err := snapshot.PackageDiagnostics(ctx, failed...)
	if err != nil {
		return err
	}
	large, err := snapshot.SemadexLargeC(ctx)
	if err != nil {
		return err
	}
	for _, from := range []diagMap{types, large} {
		for uri, ds := range from {
			if cache.SemadexIsC(uri.Path()) {
				found[uri] = append(found[uri], ds...)
			}
		}
	}
	for uri, ds := range found {
		if _, ok := all[uri]; !ok {
			all[uri] = nil
		}
		for _, d := range ds {
			same := func(o *cache.Diagnostic) bool { return o.Range == d.Range && o.Message == d.Message }
			if !slices.ContainsFunc(all[uri], same) {
				all[uri] = append(all[uri], d)
			}
		}
	}
	return nil
}

// ownLibrary reports whether a file is part of a standard library that comes with the project, such as
// src/runtime of TinyGo. Only the project's own compiler builds that.
func ownLibrary(root, path string) bool {
	rel, err := filepath.Rel(root, path)
	if err != nil {
		return false
	}
	dir := root
	for _, part := range strings.Split(filepath.Dir(rel), string(filepath.Separator)) {
		dir = filepath.Join(dir, part)
		if part == "src" && exists(filepath.Join(dir, "runtime")) && exists(filepath.Join(dir, "reflect")) && !exists(filepath.Join(dir, "go.mod")) {
			return true
		}
	}
	return false
}

func ignoredByGo(rel string) bool {
	return slices.ContainsFunc(strings.Split(filepath.ToSlash(rel), "/"), func(part string) bool {
		return part == "testdata" || part != "" && (part[0] == '_' || part[0] == '.')
	})
}

// ignoredFiles returns the Go files that are in no package: those in folders such as testdata, and
// programs of their own, with `//go:build ignore`. So are pages that no Go code loads as a template.
func (s *server) ignoredFiles(ctx context.Context, views []*cache.View) []protocol.DocumentURI {
	var out []protocol.DocumentURI
	for _, v := range views {
		root := v.Root().Path()
		filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
			if err != nil || ctx.Err() != nil {
				return ctx.Err()
			}
			if d.IsDir() {
				return nil
			}
			if strings.HasSuffix(path, ".s") || cache.SemadexIsC(path) || slices.Contains(v.Folder().Options.TemplateExtensions, strings.TrimPrefix(filepath.Ext(path), ".")) {
				out = append(out, protocol.URIFromPath(path)) // only the assembler can tell
				return nil
			}
			if !strings.HasSuffix(path, ".go") {
				return nil
			}
			rel, err := filepath.Rel(root, path)
			uri := protocol.URIFromPath(path)
			if err == nil && ignoredByGo(rel) || ownLibrary(root, path) || cache.SemadexAlone(ctx, s.session, v, uri) {
				out = append(out, uri)
			}
			return nil
		})
	}
	return out
}

func (s *server) diagnoseWorkspace(ctx context.Context, snapshot *cache.Snapshot, all diagMap) error {
	mps, err := snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return err
	}
	s.reportLoadError(ctx, snapshot)
	add := func(ds diagMap) {
		for uri, ds := range ds {
			for _, d := range ds {
				same := func(o *cache.Diagnostic) bool { return o.Range == d.Range && o.Message == d.Message }
				if !slices.ContainsFunc(all[uri], same) {
					all[uri] = append(all[uri], d)
				}
			}
		}
	}
	module, err := moduleDiagnostics(ctx, snapshot)
	if err != nil {
		return err
	}
	add(module)
	for _, uri := range snapshot.View().SemadexModFiles() {
		if _, ok := all[uri]; !ok && filepath.Base(uri.Path()) != "go.sum" {
			all[uri] = nil // done, nobody has to ask about it again
		}
	}

	// The widest package per path is the one to analyze; see fileDiagnosticsOf.
	widest := make(map[metadata.PackagePath]*metadata.Package)
	mps = slices.DeleteFunc(mps, func(mp *metadata.Package) bool {
		files := mp.CompiledGoFiles
		if len(files) == 0 {
			files = mp.GoFiles // the C compiler failed
		}
		return !slices.ContainsFunc(files, func(u protocol.DocumentURI) bool {
			rel, err := filepath.Rel(snapshot.View().Root().Path(), u.Path())
			return !snapshot.IgnoredFile(u) && !(err == nil && ignoredByGo(rel)) && !ownLibrary(snapshot.View().Root().Path(), u.Path()) // open files bring theirs
		})
	})
	for _, mp := range mps {
		if w := widest[mp.PkgPath]; w == nil || len(mp.CompiledGoFiles) > len(w.CompiledGoFiles) {
			widest[mp.PkgPath] = mp
		}
	}
	slices.SortFunc(mps, func(a, b *metadata.Package) int { return strings.Compare(string(a.ID), string(b.ID)) })
	broken := make(map[string]bool) // names of packages with syntax errors
	for batch := range slices.Chunk(mps, checkBatch) {
		var ids []metadata.PackageID
		analyze := make(map[metadata.PackageID]*metadata.Package)
		for _, mp := range batch {
			ids = append(ids, mp.ID)
			if widest[mp.PkgPath] == mp {
				analyze[mp.ID] = mp
			}
		}
		types, err := snapshot.PackageDiagnostics(ctx, ids...)
		if err != nil {
			return fmt.Errorf("checking packages: %w", err)
		}
		analysis, err := golang.Analyze(ctx, snapshot, analyze, nil)
		if err != nil {
			return fmt.Errorf("analyzing packages: %w", err)
		}
		found := make(diagMap)
		for _, mp := range batch {
			if syntaxErrors(mp, types) {
				broken[string(mp.Name)] = true
				for _, uri := range mp.CompiledGoFiles {
					types[uri] = onlySyntax(types[uri])
				}
			}
			badImport(mp, types)
			oneFolder(ctx, snapshot, types)
			files := mp.CompiledGoFiles
			for _, uri := range files {
				types[uri] = missingFolder(ctx, snapshot, withoutGuesses(ctx, snapshot, mp, types[uri]))
			}
			if cache.SemadexCFailed(mp) {
				files = slices.Clone(files)
				for uri := range types {
					types[uri] = withoutC(types[uri])
					if cache.SemadexIsC(uri.Path()) {
						files = append(files, uri)
					}
				}
			}
			for _, uri := range files {
				if _, done := found[uri]; !done && uri.Path() != "" {
					found[uri] = advice(ctx, snapshot, uri, golang.CombineDiagnostics(types[uri], unlessTorn(types[uri], analysis[uri])))
					if _, ok := all[uri]; !ok {
						all[uri] = nil // checked, and clean so far
					}
				}
			}
		}
		add(found)
	}
	templates, err := golang.SemadexTemplatesOf(ctx, snapshot)
	if err != nil {
		return fmt.Errorf("checking templates: %w", err)
	}
	for uri := range templates.Files {
		if _, ok := all[uri]; !ok {
			all[uri] = nil
		}
	}
	add(templates.Problems)
	if len(broken) > 0 {
		for uri, ds := range all {
			all[uri] = slices.DeleteFunc(ds, func(d *cache.Diagnostic) bool {
				name, ok := strings.CutPrefix(d.Message, "undefined: ")
				pkg, _, dotted := strings.Cut(name, ".")
				return ok && dotted && broken[pkg]
			})
		}
	}
	return nil
}

// A syntax error can hide declarations, so that uses of them elsewhere in the package look wrong.
// The Go compiler doesn't look further than the syntax then either.
func syntaxErrors(mp *metadata.Package, types diagMap) bool {
	return slices.ContainsFunc(mp.CompiledGoFiles, func(uri protocol.DocumentURI) bool {
		return slices.ContainsFunc(types[uri], func(d *cache.Diagnostic) bool { return d.Source == cache.ParseError })
	})
}

// withoutGuesses leaves out what the type checker concludes from constants that it doesn't know, as
// the C compiler failed on the package that has them: that all of them are the same.
func withoutGuesses(ctx context.Context, snapshot *cache.Snapshot, mp *metadata.Package, ds []*cache.Diagnostic) []*cache.Diagnostic {
	if cache.SemadexCFailed(mp) {
		if of := cTypes(ctx, snapshot, mp); of != nil {
			ds = slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
				return d.Source == cache.TypeError && of.MatchString(d.Message)
			})
		}
	}
	var unknown []string // packages with types that the C compiler was to tell
	guess := func(d *cache.Diagnostic) bool {
		switch d.Code {
		case "UnusedImport":
			return true
		case "DuplicateLitKey", "DuplicateCase":
			return strings.Contains(d.Message, " unknown ")
		case "IncompatibleAssign", "InvalidConversion", "InvalidIndex":
			return unknown == nil || slices.ContainsFunc(unknown, func(pkg string) bool { return strings.Contains(d.Message, pkg+".") })
		}
		return false
	}
	if !slices.ContainsFunc(ds, guess) {
		return ds
	}
	failed := cache.SemadexCFailed(mp)
	for _, id := range mp.DepsByPkgPath {
		if dep := snapshot.Metadata(id); dep != nil {
			if cache.SemadexCFailed(dep) {
				failed = true
				unknown = append(unknown, string(dep.Name))
			}
		}
	}
	if !failed || !slices.ContainsFunc(ds, guess) {
		return ds
	}
	if unknown == nil {
		unknown = []string{}
	}
	own := cache.SemadexCFailed(mp)
	out := slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
		return guess(d) || own && d.Code == "InvalidConversion" // often to a type made of a C one
	})
	if len(unknown) > 0 {
		// Say once what is not known.
		first := *ds[slices.IndexFunc(ds, guess)]
		first.Code, first.CodeHref, first.Severity, first.SuggestedFixes, first.BundledFixes, first.Related, first.Tags = "", "", protocol.SeverityWarning, nil, nil, nil, nil
		first.Message = fmt.Sprintf("the C code of %s doesn't compile here, so what this file does with it was not checked", strings.Join(slices.Sorted(slices.Values(unknown)), ", "))
		out = append(out, &first)
	}
	return out
}

// cTypes matches the names of the types of a package that are made of C ones: `type header C.header`.
func cTypes(ctx context.Context, snapshot *cache.Snapshot, mp *metadata.Package) *regexp.Regexp {
	made := map[string]map[string]bool{"C": nil} // by name, what the type mentions
	for _, uri := range mp.GoFiles {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			continue
		}
		pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
		if err != nil {
			continue
		}
		for _, d := range pgf.File.Decls {
			d, ok := d.(*ast.GenDecl)
			if !ok || d.Tok != token.TYPE {
				continue
			}
			for _, spec := range d.Specs {
				spec := spec.(*ast.TypeSpec)
				names := make(map[string]bool)
				ast.Inspect(spec.Type, func(n ast.Node) bool {
					switch n := n.(type) {
					case *ast.StructType, *ast.InterfaceType, *ast.FuncType:
						return false // known, whatever the parts are
					case *ast.Ident:
						names[n.Name] = true
					}
					return true
				})
				made[spec.Name.Name] = names
			}
		}
	}
	ofC := map[string]bool{"C": true}
	for again := true; again; {
		again = false
		for name, names := range made {
			for of := range names {
				if ofC[of] && !ofC[name] {
					ofC[name], again = true, true
				}
			}
		}
	}
	delete(ofC, "C")
	if len(ofC) == 0 {
		return nil
	}
	return regexp.MustCompile(`\b(?:` + strings.Join(slices.Sorted(maps.Keys(ofC)), "|") + `)\b`)
}

// badImport leaves only the error itself where an import is no path at all, such as an empty one: the go
// command then lists no imports of the package, and each of the others would be called missing.
func badImport(mp *metadata.Package, types diagMap) {
	bad := func(d *cache.Diagnostic) bool { return d.Code == "BadImportPath" }
	if !slices.ContainsFunc(mp.CompiledGoFiles, func(uri protocol.DocumentURI) bool { return slices.ContainsFunc(types[uri], bad) }) {
		return
	}
	for _, uri := range mp.CompiledGoFiles {
		types[uri] = slices.DeleteFunc(slices.Clone(types[uri]), func(d *cache.Diagnostic) bool {
			return d.Code == "BrokenImport" && strings.Contains(d.Message, "(missing metadata for import of ") ||
				d.Source == cache.ListError && strings.Contains(d.Message, "invalid import path")
		})
	}
}

// oneFolder leaves the error of a folder with two packages where the package clause has to change. The
// go command says it of every file there, and the type checker of those that differ from the first.
func oneFolder(ctx context.Context, snapshot *cache.Snapshot, types diagMap) {
	odd := func(d *cache.Diagnostic) bool {
		return d.Source == cache.ListError && strings.HasPrefix(d.Message, "found packages ") || d.Code == "MismatchedPkgName"
	}
	usual := make(map[string]string) // by folder
	for uri, ds := range types {
		if !slices.ContainsFunc(ds, odd) {
			continue
		}
		dir := filepath.Dir(uri.Path())
		if _, ok := usual[dir]; !ok {
			usual[dir] = usualPackage(ctx, snapshot, dir)
		}
		name, rng := packageClause(ctx, snapshot, uri)
		if usual[dir] == "" || name == "" {
			continue
		}
		types[uri] = slices.DeleteFunc(slices.Clone(ds), odd)
		if name != usual[dir] {
			types[uri] = append(types[uri], &cache.Diagnostic{
				URI: uri, Range: rng, Severity: protocol.SeverityError, Source: cache.TypeError, Code: "MismatchedPkgName",
				Message: fmt.Sprintf("package %s; expected package %s", name, usual[dir]),
			})
		}
	}
}

// usualPackage returns the name of the package that most files of a folder are in.
func usualPackage(ctx context.Context, snapshot *cache.Snapshot, dir string) string {
	files := make(map[string]int)
	entries, err := os.ReadDir(dir)
	if err != nil {
		return ""
	}
	for _, e := range entries {
		if ok, err := build.Default.MatchFile(dir, e.Name()); err == nil && ok && strings.HasSuffix(e.Name(), ".go") {
			if name, _ := packageClause(ctx, snapshot, protocol.URIFromPath(filepath.Join(dir, e.Name()))); name != "" {
				files[name]++
			}
		}
	}
	names := slices.Sorted(maps.Keys(files))
	if len(names) == 0 {
		return ""
	}
	return slices.MaxFunc(names, func(a, b string) int {
		if files[a] == files[b] && b == filepath.Base(dir) {
			return -1
		}
		return cmp.Compare(files[a], files[b])
	})
}

// packageClause returns the package that a file is part of, also if it has tests from outside.
func packageClause(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI) (string, protocol.Range) {
	fh, err := snapshot.ReadFile(ctx, uri)
	if err != nil {
		return "", protocol.Range{}
	}
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Header)
	if err != nil || pgf.File.Name == nil {
		return "", protocol.Range{}
	}
	rng, err := pgf.NodeRange(pgf.File.Name)
	if err != nil {
		return "", protocol.Range{}
	}
	name := pgf.File.Name.Name
	if strings.HasSuffix(uri.Path(), "_test.go") {
		name = strings.TrimSuffix(name, "_test")
	}
	return name, rng
}

var brokenImport = regexp.MustCompile(`^could not import (\S+)`)

// withoutUnnamed leaves out that a name is undefined where it is the name of a missing package. The type
// checker takes the last part of the path for the name, such as v2 of example.com/jwt/v2.
func withoutUnnamed(ds []*cache.Diagnostic) []*cache.Diagnostic {
	names := make(map[string]bool)
	for _, d := range ds {
		if m := brokenImport.FindStringSubmatch(d.Message); m != nil && d.Code == "BrokenImport" {
			names[imports.ImportPathToAssumedName(m[1])] = true
		}
	}
	if len(names) == 0 {
		return ds
	}
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
		name, ok := strings.CutPrefix(d.Message, "undefined: ")
		return ok && d.Code == "UndeclaredName" && names[name]
	})
}

// missingFolder explains an import that fails because go.mod replaces its module with a folder that
// is not there, such as a submodule that was not fetched; `go get` would not help.
func missingFolder(ctx context.Context, snapshot *cache.Snapshot, ds []*cache.Diagnostic) []*cache.Diagnostic {
	ds = withoutUnnamed(ds)
	if snapshot.View().Type() == cache.AdHocView {
		// The comment of `package a // import "example.com/a"` can't hold without a go.mod.
		return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
			return d.Source == cache.ListError && strings.HasPrefix(d.Message, "code in directory ")
		})
	}
	if !slices.ContainsFunc(ds, func(d *cache.Diagnostic) bool { return d.Code == "BrokenImport" }) {
		return ds
	}
	missing := missingReplacements(ctx, snapshot)
	if len(missing) == 0 {
		return ds
	}
	ds = slices.Clone(ds)
	for i, d := range ds {
		if d.Code != "BrokenImport" {
			continue
		}
		rest, _ := strings.CutPrefix(d.Message, "could not import ")
		path, _, _ := strings.Cut(rest, " ")
		for _, r := range missing {
			if path == r.Old.Path || strings.HasPrefix(path, r.Old.Path+"/") {
				other := *d
				other.Message = fmt.Sprintf("could not import %s (go.mod replaces its module with %s, which does not exist)", path, r.New.Path)
				other.SuggestedFixes, other.BundledFixes = nil, nil
				ds[i] = &other
				break
			}
		}
	}
	return ds
}

// missingReplacements returns what go.mod files replace with folders that have no module.
func missingReplacements(ctx context.Context, snapshot *cache.Snapshot) (out []*modfile.Replace) {
	for _, uri := range snapshot.View().ModFiles() {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err != nil {
			continue
		}
		pm, err := snapshot.ParseMod(ctx, fh)
		if err != nil {
			continue
		}
		for _, r := range pm.File.Replace {
			dir := filepath.FromSlash(r.New.Path)
			if r.New.Version != "" {
				continue
			}
			if !filepath.IsAbs(dir) {
				dir = filepath.Join(uri.DirPath(), dir)
			}
			if !exists(filepath.Join(dir, "go.mod")) {
				out = append(out, r)
			}
		}
	}
	return out
}

// withoutC leaves out that C names are unknown, because the C code doesn't compile.
func withoutC(ds []*cache.Diagnostic) []*cache.Diagnostic {
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool { return strings.HasPrefix(d.Message, "undefined: C.") })
}

// unlessTorn drops the advice for a file that has a syntax error: its code is not what it looks like.
// Without the closing brace before it, a function would be unreachable code to remove.
func unlessTorn(types, advice []*cache.Diagnostic) []*cache.Diagnostic {
	if slices.ContainsFunc(types, func(d *cache.Diagnostic) bool { return d.Source == cache.ParseError }) {
		return nil
	}
	return advice
}

func onlySyntax(ds []*cache.Diagnostic) []*cache.Diagnostic {
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool { return d.Source != cache.ParseError })
}
