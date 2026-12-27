// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"cmp"
	"context"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"

	"golang.org/x/sync/errgroup"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/goasm"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

// mostBuilds limits how many other builds a check of the whole project loads.
const mostBuilds = 12

// describe names a build as a person would, such as "GOOS=windows GOARCH=amd64".
func describe(b *cache.SemadexBuild) string {
	if b.Module != "" {
		return "the module in " + strings.Join(append([]string{b.Module}, b.Env...), " with ")
	}
	if len(b.Env) == 0 {
		return "the usual build"
	}
	return strings.Join(b.Env, " ")
}

// elsewhere returns the other builds of the project, and the other modules of the repository that
// belong to it, as far as they have files that are wanted.
func (s *server) elsewhere(ctx context.Context, snapshot *cache.Snapshot, wanted func(protocol.DocumentURI, []byte) bool) ([]*cache.SemadexBuild, error) {
	out, err := s.session.SemadexOtherBuilds(ctx, snapshot, wanted)
	if err != nil {
		return nil, err
	}
	modules, err := s.session.SemadexNeighbours(ctx, snapshot, wanted)
	if err != nil {
		return nil, err
	}
	builds := make([][]*cache.SemadexBuild, len(modules))
	if err := s.inEach(ctx, modules, func(i int, other *cache.Snapshot) (err error) {
		builds[i], err = s.session.SemadexOtherBuilds(ctx, other, wanted)
		for _, b := range builds[i] {
			b.Module = modules[i].Module
		}
		return err
	}); err != nil {
		return nil, err
	}
	for i, m := range modules {
		out = append(append(out, m), builds[i]...)
	}
	return out, nil
}

// A buildError says for which other build something does not compile.
type buildError struct {
	build string
	err   error
}

func (e *buildError) Error() string { return fmt.Sprintf("with %s, %v", e.build, e.err) }
func (e *buildError) Unwrap() error { return e.err }

// ours refuses changes to the code of others. A library from the module cache can use what is declared
// here: a module of the repository builds it with this code through a replace directive.
func ours(snapshot *cache.Snapshot, changes []protocol.DocumentChange) error {
	env := snapshot.View().Folder().Env
	for _, ch := range changes {
		for _, uri := range changedURIs(ch) {
			for _, dir := range []string{env.GOMODCACHE, env.GOROOT} {
				if name, ok := strings.CutPrefix(uri.Path(), dir+string(filepath.Separator)); ok && dir != "" {
					return fmt.Errorf("%s uses it too, and that is not part of this project", filepath.ToSlash(name))
				}
			}
		}
	}
	return nil
}

// verify refuses changes that would not compile, also not for the systems and build tags of files
// that are not in this build.
func (s *server) verify(ctx context.Context, snapshot *cache.Snapshot, changes []protocol.DocumentChange) error {
	if err := ours(snapshot, changes); err != nil {
		return err
	}
	if err := golang.SemadexVerify(ctx, snapshot, changes); err != nil {
		return err
	}
	if err := golang.SemadexKeepsExamples(ctx, snapshot, changes); err != nil {
		return err
	}
	wanted, err := golang.SemadexAffected(ctx, snapshot, changes)
	if err != nil || wanted == nil {
		return err
	}
	builds, err := s.elsewhere(ctx, snapshot, wanted)
	if err != nil {
		return err
	}
	return s.verifyIn(ctx, builds, changes)
}

// inEach calls do in each build, some at the same time.
func (s *server) inEach(ctx context.Context, builds []*cache.SemadexBuild, do func(i int, other *cache.Snapshot) error) error {
	g, ctx := errgroup.WithContext(ctx)
	g.SetLimit(max(1, min(runtime.GOMAXPROCS(0)-1, 4)))
	for i, b := range builds {
		g.Go(func() error {
			if ctx.Err() != nil {
				return ctx.Err()
			}
			return s.session.SemadexIn(ctx, b, func(other *cache.Snapshot) error { return do(i, other) })
		})
	}
	return g.Wait()
}

func (s *server) verifyIn(ctx context.Context, builds []*cache.SemadexBuild, changes []protocol.DocumentChange) error {
	return s.inEach(ctx, builds, func(i int, other *cache.Snapshot) error {
		if err := golang.SemadexVerify(ctx, other, changes); err != nil {
			return &buildError{describe(builds[i]), err}
		}
		return nil
	})
}

// places returns where the other build has the same thing: the place itself, or, if its file is not
// in that build, another that names it. A call in a file of both builds leads from open in
// open_linux.go to open in open_windows.go.
func places(ctx context.Context, other *cache.Snapshot, first protocol.Location, more []protocol.Location) []protocol.Location {
	var out []protocol.Location
	known := make(map[protocol.DocumentURI]bool)
	for _, loc := range append([]protocol.Location{first}, more...) {
		in, ok := known[loc.URI]
		if !ok {
			if !other.SemadexForeign(ctx, loc.URI) {
				mps, err := other.MetadataForFile(ctx, loc.URI, false)
				in = err == nil && len(mps) > 0
			}
			known[loc.URI] = in
		}
		if in {
			out = append(out, loc)
		}
	}
	return out
}

// renameInOtherBuilds adds the places in files for other systems and build tags.
func (s *server) renameInOtherBuilds(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, params *protocol.RenameParams, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	name, wanted := golang.SemadexNamedAt(ctx, snapshot, fh, params.Range)
	if wanted == nil {
		return changes, nil
	}
	builds, err := s.elsewhere(ctx, snapshot, wanted)
	if err != nil {
		return nil, err
	}
	var renamed []protocol.Location
	for _, ch := range changes {
		if ch.TextDocumentEdit == nil {
			return changes, nil // a package that moves
		}
		uri := ch.TextDocumentEdit.TextDocument.URI
		for _, e := range protocol.AsTextEdits(ch.TextDocumentEdit.Edits) {
			renamed = append(renamed, protocol.Location{URI: uri, Range: e.Range})
		}
	}
	more := make([][]protocol.DocumentChange, len(builds))
	checked := make([]bool, len(builds))
	if err := s.inEach(ctx, builds, func(n int, other *cache.Snapshot) error {
		for i, at := range places(ctx, other, protocol.Location{URI: fh.URI(), Range: params.Range}, renamed) {
			fh, err := other.ReadFile(ctx, at.URI)
			if err != nil {
				return err
			}
			if there, _ := golang.SemadexNamedAt(ctx, other, fh, at.Range); there != name {
				continue // the edit of an import, or of a comment
			}
			more[n], err = golang.SemadexRenameElsewhere(ctx, other, fh, at.Range, params.NewName)
			if err != nil {
				if i > 0 && strings.Contains(err.Error(), "no identifier") || strings.Contains(err.Error(), "no object") {
					continue
				}
				return fmt.Errorf("with %s: %w", describe(builds[n]), err)
			}
			checked[n] = true
			return nil
		}
		return nil
	}); err != nil {
		return nil, err
	}
	for _, m := range more {
		changes = mergeChanges(changes, m)
	}
	// Where nothing names it, a type may no longer implement an interface.
	done := make(map[string]bool)
	for i, b := range builds {
		done[describe(b)] = checked[i]
	}
	if wanted, err = golang.SemadexImplementing(ctx, snapshot, changes); err != nil || wanted == nil {
		return changes, err
	}
	if builds, err = s.elsewhere(ctx, snapshot, wanted); err != nil {
		return nil, err
	}
	builds = slices.DeleteFunc(builds, func(b *cache.SemadexBuild) bool { return done[describe(b)] })
	if err := s.verifyIn(ctx, builds, changes); err != nil {
		return nil, refusal(s, err)
	}
	return changes, nil
}

// refactorElsewhere adds what the refactoring changes in files that only other builds and modules
// have. Files that are changed already need the same there. What was in the way there is returned by
// build. It matters only if the result doesn't compile: where nothing uses it, nothing is to do.
func (s *server) refactorElsewhere(ctx context.Context, snapshot *cache.Snapshot, r golang.SemadexRefactoring, changes []protocol.DocumentChange) (_ []protocol.DocumentChange, obstacles map[string]error, err error) {
	wanted, err := golang.SemadexAffected(ctx, snapshot, changes)
	if err != nil || wanted == nil {
		return changes, nil, err
	}
	builds, err := s.elsewhere(ctx, snapshot, wanted)
	if err != nil {
		return nil, nil, err
	}
	r = r.Elsewhere(snapshot)
	obstacles = make(map[string]error)
	changed := make(map[protocol.DocumentURI]bool)
	for _, ch := range changes {
		for _, uri := range changedURIs(ch) {
			changed[uri] = true
		}
	}
	more, inTheWay := make([][]protocol.DocumentChange, len(builds)), make([]error, len(builds))
	if err := s.inEach(ctx, builds, func(i int, other *cache.Snapshot) error {
		if len(places(ctx, other, r.Loc, nil)) == 0 {
			return nil // it declares something else there, or nothing: verify tells
		}
		fh, err := other.ReadFile(ctx, r.Loc.URI)
		if err != nil {
			return err
		}
		more[i], inTheWay[i] = golang.SemadexRefactor(ctx, other, fh, r)
		return ctx.Err()
	}); err != nil {
		return nil, nil, err
	}
	for i, b := range builds {
		if inTheWay[i] != nil {
			obstacles[describe(b)] = inTheWay[i]
			continue
		}
		var added []protocol.DocumentChange
		for _, ch := range more[i] {
			if !slices.ContainsFunc(changedURIs(ch), func(uri protocol.DocumentURI) bool { return changed[uri] }) {
				added = append(added, ch)
			}
		}
		for _, ch := range added {
			for _, uri := range changedURIs(ch) {
				changed[uri] = true
			}
		}
		changes = append(changes, added...)
	}
	return changes, obstacles, nil
}

func changedURIs(ch protocol.DocumentChange) []protocol.DocumentURI {
	switch {
	case ch.TextDocumentEdit != nil:
		return []protocol.DocumentURI{ch.TextDocumentEdit.TextDocument.URI}
	case ch.CreateFile != nil:
		return []protocol.DocumentURI{ch.CreateFile.URI}
	case ch.RenameFile != nil:
		return []protocol.DocumentURI{ch.RenameFile.OldURI, ch.RenameFile.NewURI}
	case ch.DeleteFile != nil:
		return []protocol.DocumentURI{ch.DeleteFile.URI}
	}
	return nil
}

// mergeChanges adds edits that are not there yet.
func mergeChanges(changes, more []protocol.DocumentChange) []protocol.DocumentChange {
	for _, ch := range more {
		if ch.TextDocumentEdit == nil {
			continue
		}
		at := slices.IndexFunc(changes, func(c protocol.DocumentChange) bool {
			return c.TextDocumentEdit != nil && c.TextDocumentEdit.TextDocument.URI == ch.TextDocumentEdit.TextDocument.URI
		})
		if at < 0 {
			changes = append(changes, ch)
			continue
		}
		have := protocol.AsTextEdits(changes[at].TextDocumentEdit.Edits)
		for _, e := range protocol.AsTextEdits(ch.TextDocumentEdit.Edits) {
			if !slices.Contains(have, e) {
				have = append(have, e)
			}
		}
		slices.SortStableFunc(have, func(a, b protocol.TextEdit) int { return protocol.CompareRange(a.Range, b.Range) })
		changes[at].TextDocumentEdit.Edits = protocol.AsAnnotatedTextEdits(have)
	}
	return changes
}

// referencesInOtherBuilds adds the uses in files for other systems and build tags.
func (s *server) referencesInOtherBuilds(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, params *protocol.ReferenceParams, refs []protocol.Location) ([]protocol.Location, error) {
	ctx, forget := cache.SemadexKeep(ctx)
	defer forget()
	name, wanted := golang.SemadexNamedAt(ctx, snapshot, fh, params.Range)
	if wanted == nil {
		return refs, nil
	}
	builds, err := s.elsewhere(ctx, snapshot, wanted)
	if err != nil {
		return nil, err
	}
	first := protocol.Location{URI: fh.URI(), Range: params.Range}
	more := make([][]protocol.Location, len(builds))
	if err := s.inEach(ctx, builds, func(i int, other *cache.Snapshot) error {
		for _, at := range places(ctx, other, first, refs) {
			fh, err := other.ReadFile(ctx, at.URI)
			if err != nil {
				return err
			}
			if there, _ := golang.SemadexNamedAt(ctx, other, fh, at.Range); there != name {
				continue
			}
			if more[i], err = golang.References(ctx, other, fh, at.Range, params.Context.IncludeDeclaration); err == nil {
				return nil
			}
		}
		return nil
	}); err != nil {
		return nil, err
	}
	found := slices.Clone(refs)
	known := make(map[protocol.Location]bool)
	for _, loc := range refs {
		known[loc] = true
	}
	for _, loc := range slices.Concat(more...) {
		if !known[loc] {
			known[loc] = true
			found = append(found, loc)
		}
	}
	return found, nil
}

// diagnoseOtherBuilds checks the files that are not in the build of the snapshot, and what goes
// wrong next to them only for their system or build tags.
func (s *server) diagnoseOtherBuilds(ctx context.Context, snapshot *cache.Snapshot, all diagMap) error {
	builds, err := s.session.SemadexOtherBuilds(ctx, snapshot, func(protocol.DocumentURI, []byte) bool { return true })
	if err != nil {
		return err
	}
	for _, b := range builds {
		b.Files = slices.DeleteFunc(b.Files, func(uri protocol.DocumentURI) bool { return ownLibrary(snapshot.View().Root().Path(), uri.Path()) })
	}
	builds = slices.DeleteFunc(builds, func(b *cache.SemadexBuild) bool { return len(b.Files) == 0 })
	// Those with the most files first; what is left is mostly rare processors.
	slices.SortStableFunc(builds, func(a, b *cache.SemadexBuild) int { return len(b.Files) - len(a.Files) })
	for i, b := range builds {
		if i >= mostBuilds {
			for _, uri := range b.Files {
				if fh, err := snapshot.ReadFile(ctx, uri); err == nil {
					if all[uri], err = outsideBuild(ctx, snapshot, fh, nil, false); err != nil {
						return err
					}
				}
			}
			continue
		}
		key := string(snapshot.View().Root()) + " " + describe(b)
		if known, ok := s.otherBuilds.Load(key); ok && known.(*buildReport).current(ctx, snapshot, b) {
			known.(*buildReport).addTo(all)
			continue
		}
		report := &buildReport{own: make(diagMap), shared: make(diagMap), files: make(map[protocol.DocumentURI]file.Hash), listed: make(map[string]int), of: b.Files}
		err := s.session.SemadexIn(ctx, b, func(other *cache.Snapshot) error {
			// Types from the narrowest package, analyzers on the widest; see fileDiagnosticsOf.
			packages := make(map[metadata.PackageID]bool)
			analyze := make(map[metadata.PackageID]*metadata.Package)
			within := make(map[protocol.DocumentURI]*metadata.Package)
			withoutTests := make(map[metadata.PackageID]bool)
			for _, uri := range b.Files {
				mps, err := other.MetadataForFile(ctx, uri, false)
				if err != nil {
					return err
				}
				if len(mps) == 0 || metadata.IsCommandLineArguments(mps[0].ID) {
					fh, err := other.ReadFile(ctx, uri)
					if err != nil {
						return err
					}
					if report.own[uri], err = outsideBuild(ctx, other, fh, nil, false); err != nil {
						return err
					}
					continue
				}
				within[uri] = mps[0]
				packages[mps[0].ID] = true
				widest := mps[len(mps)-1]
				if widest != mps[0] && sourceSize(widest) > largePackage {
					widest = mps[0]
					withoutTests[widest.ID] = true
				}
				if b.Named && !other.SemadexAssumesC(ctx, mps[0].ID) {
					analyze[widest.ID] = widest
				}
			}
			found, err := other.PackageDiagnostics(ctx, slices.Collect(maps.Keys(packages))...)
			if err != nil {
				return err
			}
			analysis, err := golang.Analyze(ctx, other, analyze, nil)
			for uri, mp := range within {
				if withoutTests[mp.ID] {
					analysis[uri] = slices.DeleteFunc(slices.Clone(analysis[uri]), func(d *cache.Diagnostic) bool { return d.Source == "unusedfunc" })
				}
			}
			if err != nil {
				return err
			}
			incomplete := other.SemadexIncomplete(ctx)
			for uri, mp := range within {
				ds := found[uri]
				if syntaxErrors(mp, found) {
					ds = onlySyntax(ds)
				}
				ds = advice(ctx, other, uri, golang.CombineDiagnostics(ds, unlessTorn(ds, analysis[uri])))
				ds = slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool { return onPurpose(d) || (!b.Named || incomplete) && missing(d) })
				ds = withoutClashes(ctx, other, mp, notMeant(ctx, snapshot, other, mp, ds))
				report.own[uri] = withoutUnknownC(ctx, other, mp, ds)
				if report.own[uri], err = noC(ctx, other, uri, report.own[uri]); err != nil {
					return err
				}
			}
			if !b.Named || incomplete {
				found = nil
			}
			var broken []*cache.Diagnostic
			for uri, ds := range found {
				if slices.Contains(b.Files, uri) || strings.HasSuffix(string(uri), "_test.go") {
					continue
				}
				var mp *metadata.Package // none for go.mod
				if mps, err := other.MetadataForFile(ctx, uri, false); err == nil && len(mps) > 0 {
					mp = mps[0]
				}
				ds = withoutUnknownC(ctx, other, mp, withoutClashes(ctx, other, mp, notMeant(ctx, snapshot, other, mp, ds)))
				for _, d := range ds {
					// A tag that we choose can also bring files of a library, such as programs that write its tables.
					library := mp == nil && strings.Contains(d.Message, "found packages ") && len(other.View().SemadexChosenTags()) > 0
					if d.Severity != protocol.SeverityError || onPurpose(d) || library {
						continue
					}
					here := *d
					here.Message += " (with " + describe(b) + ")"
					report.shared[uri] = append(report.shared[uri], &here)
					broken = append(broken, &here)
				}
			}
			if len(broken) > mostBroken {
				// A file or two for a system don't mean that the whole project should run there.
				first := slices.MinFunc(broken, func(a, b *cache.Diagnostic) int {
					return cmp.Or(strings.Compare(string(a.URI), string(b.URI)), protocol.CompareRange(a.Range, b.Range))
				})
				first.Severity = protocol.SeverityWarning
				first.Message += fmt.Sprintf("; %d more places fail with %s, so the project may not be meant for it", len(broken)-1, describe(b))
				report.shared = diagMap{first.URI: {first}}
			}
			return report.remember(ctx, other, slices.Collect(maps.Keys(packages)))
		})
		if err != nil {
			return err
		}
		s.otherBuilds.Store(key, report)
		report.addTo(all)
	}
	return nil
}

// A buildReport is what was found in another build, and what it depends on. Loading a build takes a
// second or so, too long to do it again when nothing it uses has changed.
type buildReport struct {
	of          []protocol.DocumentURI
	own, shared diagMap // in the build's own files, and in those that the usual build has too
	files       map[protocol.DocumentURI]file.Hash
	listed      map[string]int // how many files each folder has
}

// remember notes the project's files behind the packages.
func (r *buildReport) remember(ctx context.Context, snapshot *cache.Snapshot, ids []metadata.PackageID) error {
	add := func(uri protocol.DocumentURI) error {
		fh, err := snapshot.ReadFile(ctx, uri)
		if err == nil {
			r.files[uri] = fh.Identity().Hash
		}
		return err
	}
	seen := make(map[metadata.PackageID]bool)
	for len(ids) > 0 {
		id := ids[len(ids)-1]
		ids = ids[:len(ids)-1]
		mp := snapshot.Metadata(id)
		if seen[id] || mp == nil {
			continue
		}
		seen[id] = true
		if !snapshot.IsWorkspacePackage(id) && mp.Module != nil && !mp.Module.Main {
			continue // libraries change with go.mod
		}
		for _, uri := range mp.CompiledGoFiles {
			if err := add(uri); err != nil {
				return err
			}
			r.listed[uri.DirPath()] = 0
		}
		for _, dep := range mp.DepsByPkgPath {
			ids = append(ids, dep)
		}
		if mp.Module == nil {
			continue
		}
		// A package of the project that is missing now can come back.
		for path, dep := range mp.DepsByImpPath {
			if rest, ok := strings.CutPrefix(string(path), mp.Module.Path+"/"); ok && dep == "" {
				r.listed[filepath.Join(mp.Module.Dir, filepath.FromSlash(rest))] = 0
			}
		}
	}
	for _, uri := range r.of {
		if err := add(uri); err != nil {
			return err
		}
	}
	for _, uri := range snapshot.View().SemadexModFiles() {
		if err := add(uri); err != nil {
			return err
		}
	}
	for dir := range r.listed {
		r.listed[dir] = countGo(dir)
	}
	return nil
}

func countGo(dir string) int {
	entries, _ := os.ReadDir(dir)
	n := 0
	for _, e := range entries {
		if strings.HasSuffix(e.Name(), ".go") {
			n++
		}
	}
	return n
}

// current reports whether nothing changed since.
func (r *buildReport) current(ctx context.Context, snapshot *cache.Snapshot, b *cache.SemadexBuild) bool {
	if !slices.Equal(r.of, b.Files) {
		return false
	}
	for uri, hash := range r.files {
		if fh, err := snapshot.ReadFile(ctx, uri); err != nil || fh.Identity().Hash != hash {
			return false
		}
	}
	for dir, n := range r.listed {
		if countGo(dir) != n {
			return false
		}
	}
	return true
}

func (r *buildReport) addTo(all diagMap) {
	maps.Copy(all, r.own)
	for uri, ds := range r.shared {
		for _, d := range ds {
			if !slices.ContainsFunc(all[uri], func(have *cache.Diagnostic) bool { return have.Range == d.Range }) {
				all[uri] = append(all[uri], d)
			}
		}
	}
}

// mostBroken is how many errors next to the files for a system or tag are still worth a line each.
const mostBroken = 10

// onPurpose reports whether the error is likely there to stop a build that isn't supported: a file
// with the name of another package, or none that can be built. Programs of one file each often share a
// folder and a build tag, for `go run`.
func onPurpose(d *cache.Diagnostic) bool {
	return d.Code == "DuplicateDecl" && strings.HasPrefix(d.Message, "main redeclared") || d.Source == cache.ListError || d.Code == "MismatchedPkgName"
}

// withoutClashes leaves out errors of files that only meet because we chose a build tag for them: a
// program that is built from one of its files alone, and a tag for which other files make room, which
// belongs to a system that we don't know.
func withoutClashes(ctx context.Context, snapshot *cache.Snapshot, mp *metadata.Package, ds []*cache.Diagnostic) []*cache.Diagnostic {
	if mp == nil || len(ds) == 0 {
		return ds
	}
	tags := snapshot.View().SemadexChosenTags()
	if len(tags) == 0 {
		return ds
	}
	found, err := snapshot.PackageDiagnostics(ctx, mp.ID)
	if err != nil {
		return ds
	}
	clash, programs := false, false
	for _, uri := range mp.CompiledGoFiles {
		for _, d := range found[uri] {
			if d.Code == "DuplicateDecl" {
				clash = true
				programs = programs || strings.HasPrefix(d.Message, "main redeclared")
			}
		}
	}
	if !clash || !programs && !snapshot.SemadexMakesRoom(ctx, mp, tags) {
		return ds
	}
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
		return d.Code == "DuplicateDecl" || programs && d.Severity == protocol.SeverityError && d.Source == cache.TypeError
	})
}

// largePackage is the size in bytes from which a package is analyzed without its tests for other
// systems: with them, that can take ten times as long, and once for each system.
const largePackage = 4 << 20

func sourceSize(mp *metadata.Package) (size int64) {
	for _, uri := range mp.CompiledGoFiles {
		if info, err := os.Stat(uri.Path()); err == nil {
			size += info.Size()
		}
	}
	return size
}

// notMeant leaves out errors of what isn't there in a package that can't be meant for the build, as it
// imports one that has no files for it, and names that such files of another package would declare.
func notMeant(ctx context.Context, usual, other *cache.Snapshot, mp *metadata.Package, ds []*cache.Diagnostic) []*cache.Diagnostic {
	if mp == nil || !slices.ContainsFunc(ds, missing) {
		return ds
	}
	excluded := func(path metadata.ImportPath) bool {
		mps := usual.MetadataGraph().ForPackagePath[metadata.PackagePath(path)]
		if len(mps) > 0 && len(mps[0].GoFiles) > 0 {
			return true
		}
		if mp.Module == nil {
			return false
		}
		rel, ok := strings.CutPrefix(string(path), mp.Module.Path+"/")
		return ok && countGo(filepath.Join(mp.Module.Dir, filepath.FromSlash(rel))) > 0
	}
	for path, id := range mp.DepsByImpPath {
		if dep := other.Metadata(id); path != "unsafe" && (id == "" || dep == nil || len(dep.CompiledGoFiles) == 0) && excluded(path) {
			return slices.DeleteFunc(slices.Clone(ds), missing)
		}
	}
	return slices.DeleteFunc(slices.Clone(ds), func(d *cache.Diagnostic) bool {
		qualified, ok := strings.CutPrefix(d.Message, "undefined: ")
		pkg, name, dot := strings.Cut(qualified, ".")
		if d.Code != "UndeclaredImportedName" || !ok || !dot {
			return false
		}
		word := regexp.MustCompile(`\b` + regexp.QuoteMeta(name) + `\b`)
		for _, id := range mp.DepsByImpPath {
			dep := other.Metadata(id)
			if dep == nil || string(dep.Name) != pkg && !strings.HasSuffix(string(dep.PkgPath), "/"+pkg) {
				continue
			}
			for _, uri := range dep.IgnoredFiles {
				if fh, err := other.ReadFile(ctx, uri); err == nil && strings.HasSuffix(string(uri), ".go") {
					if src, err := fh.Content(); err == nil && word.Match(src) {
						return true
					}
				}
			}
		}
		return false
	})
}

// missing reports whether an error says that something isn't there. In a build that no file asks for by
// name, nobody says that the project works. Some have a file for the rest that breaks it on purpose.
func missing(d *cache.Diagnostic) bool {
	switch d.Code {
	case "UndeclaredName", "UndeclaredImportedName", "MissingFieldOrMethod", "MissingLitField", "BrokenImport", "InvalidIfaceAssign", "MissingInitBody":
		return true
	}
	return false
}

// withoutUnknownC leaves out errors that only say that C names are unknown in a build without a C
// compiler for its system: those of the package itself, and those that a library would declare.
func withoutUnknownC(ctx context.Context, snapshot *cache.Snapshot, mp *metadata.Package, ds []*cache.Diagnostic) []*cache.Diagnostic {
	if len(ds) == 0 || len(snapshot.View().EnvOverlay()) == 0 {
		return ds
	}
	library := mp != nil && snapshot.SemadexLacksC(ctx, mp)
	failed := mp != nil && cache.SemadexCFailed(mp)
	ds = slices.Clone(ds)
	for i, d := range ds {
		// Build tags often ask for a C library that only some have installed.
		if d.Source == cache.ListError && notInstalled.MatchString(d.Message) {
			here := *d
			here.Severity = protocol.SeverityInformation
			here.Message += "; what depends on it was not checked"
			ds[i] = &here
		}
	}
	return slices.DeleteFunc(ds, func(d *cache.Diagnostic) bool {
		return failed && strings.HasPrefix(d.Message, "undefined: C.") || library && missing(d) || strings.Contains(d.Message, "invalid type") || strings.Contains(d.Message, "build constraints exclude all Go files")
	})
}

// What gcc, clang and pkg-config say of a library that is not there.
var notInstalled = regexp.MustCompile(`No such file or directory|file not found|pkg-config|cannot find -l`)

// declaredInGo turns a rename that starts in an assembly file into one of the Go declaration.
func declaredInGo(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, at protocol.TextDocumentPositionParams) (file.Handle, protocol.TextDocumentPositionParams, error) {
	if snapshot.FileKind(fh) != file.Asm {
		return fh, at, nil
	}
	locs, err := goasm.Definition(ctx, snapshot, fh, at.Range)
	if err != nil {
		return nil, at, err
	}
	if len(locs) != 1 || filepath.Ext(locs[0].URI.Path()) != ".go" {
		return nil, at, fmt.Errorf("this name is not declared in Go; only names that Go declares can be renamed in assembly")
	}
	if fh, err = snapshot.ReadFile(ctx, locs[0].URI); err != nil {
		return nil, at, err
	}
	return fh, protocol.LocationTextDocumentPositionParams(locs[0]), nil
}
