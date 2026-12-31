// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"bytes"
	"context"
	"errors"
	"go/build/constraint"
	iofs "io/fs"
	"maps"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
	"sync"

	"golang.org/x/mod/modfile"
	"golang.org/x/tools/go/packages"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/util/pathutil"
	"golang.org/x/tools/internal/robustio"
)

// A SemadexBuild is the project for another system or with other build tags.
type SemadexBuild struct {
	Files  []protocol.DocumentURI // that are not in the build asked about
	Env    []string               // what makes it differ from the usual one
	Named  bool                   // a file asks for its system or tags by name, not only for "not Linux"
	Module string                 // its folder, if this is another module and not another build
	def    *viewDefinition
}

// SemadexAssumesC reports whether the package, or one it imports, uses C names of which nothing is
// known, because only a C compiler for the system of the build could tell. Their types are missing.
func (s *Snapshot) SemadexAssumesC(ctx context.Context, id PackageID) bool {
	if !s.view.assumesC() {
		return false
	}
	seen := make(map[PackageID]bool)
	var needs func(PackageID) bool
	needs = func(id PackageID) bool {
		mp := s.Metadata(id)
		if seen[id] || mp == nil || mp.Module == nil {
			return false
		}
		seen[id] = true
		for _, uri := range mp.CompiledGoFiles {
			if s.SemadexNoC(ctx, uri) {
				return true
			}
		}
		for _, dep := range mp.DepsByPkgPath {
			if needs(dep) {
				return true
			}
		}
		return false
	}
	return needs(id)
}

// SemadexLacksC reports whether the package imports a library that lacks files in this build because
// they use C.
func (s *Snapshot) SemadexLacksC(ctx context.Context, mp *metadata.Package) bool {
	if s.view.compilesC() {
		return false
	}
	for _, id := range mp.DepsByPkgPath {
		dep := s.Metadata(id)
		if dep == nil || dep.Module == nil || s.IsWorkspacePackage(id) {
			continue
		}
		for _, uri := range dep.IgnoredFiles {
			if filepath.Ext(uri.Path()) != ".go" {
				continue
			}
			if fh, err := s.ReadFile(ctx, uri); err == nil {
				if src, err := fh.Content(); err == nil && importsC.Match(src) {
					return true
				}
			}
		}
	}
	return false
}

// SemadexNoC reports whether the file uses C names of which nothing is known.
func (s *Snapshot) SemadexNoC(ctx context.Context, uri protocol.DocumentURI) bool {
	if !s.view.assumesC() {
		return false
	}
	fh, err := s.ReadFile(ctx, uri)
	if err != nil {
		return false
	}
	src, err := fh.Content()
	return err == nil && importsC.Match(src)
}

// SemadexOtherBuilds returns the builds for the project's files that the snapshot leaves out because
// of their names or build tags, as far as they are wanted.
func (s *Session) SemadexOtherBuilds(ctx context.Context, snapshot *Snapshot, wanted func(protocol.DocumentURI, []byte) bool) ([]*SemadexBuild, error) {
	view := snapshot.view
	if view.typ != GoModView && view.typ != GoWorkView {
		return nil, nil
	}
	var builds []*SemadexBuild
	var failed error
	needC := make(map[string][]byte)
	type candidate struct {
		uri     protocol.DocumentURI
		content []byte
	}
	var candidates []candidate
	for mod := range view.workspaceModFiles.All() {
		root := mod.DirPath()
		err := filepath.WalkDir(root, func(path string, d iofs.DirEntry, err error) error {
			if err != nil {
				return nil
			}
			name := d.Name()
			if d.IsDir() {
				if path == root {
					return ctx.Err()
				}
				if name == "vendor" || name == "testdata" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") {
					return filepath.SkipDir
				}
				if fh, err := snapshot.ReadFile(ctx, protocol.URIFromPath(filepath.Join(path, "go.mod"))); err == nil {
					if _, err := fh.Content(); err == nil {
						return filepath.SkipDir // a module of its own
					}
				}
				return ctx.Err()
			}
			if !strings.HasSuffix(name, ".go") || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_") {
				return nil
			}
			uri := protocol.URIFromPath(path)
			fh, err := snapshot.ReadFile(ctx, uri)
			if err != nil {
				return err
			}
			src, err := fh.Content()
			if err != nil {
				return nil
			}
			content := constraintsAndC(file.Go, src)
			if view.semadexMatches(path, content) || semadexAlone(content, view.folder.Options.StandaloneTags) {
				return nil
			}
			if importsC.Match(src) {
				needC[path] = content
			}
			if wanted(uri, src) {
				candidates = append(candidates, candidate{uri, content})
			}
			return nil
		})
		if err != nil {
			failed = err
		}
	}
	for _, c := range candidates {
		path := c.uri.Path()
		i := slices.IndexFunc(builds, func(b *SemadexBuild) bool { return b.def.semadexMatches(path, c.content) })
		if i < 0 {
			def := *view.viewDefinition
			def.envOverlay = nil
			if !def.semadexMatches(path, c.content) {
				if def.envOverlay = def.semadexEnv(path, c.content); def.envOverlay == nil {
					continue // nothing we know of builds it
				}
			}
			// Files that need C there belong to the project, too.
			for p, content := range needC {
				if def.assumeFor(path, c.content, p, content) {
					break
				}
			}
			i = len(builds)
			builds = append(builds, &SemadexBuild{Env: def.EnvOverlay(), def: &def})
		}
		b := builds[i]
		b.Files = append(b.Files, c.uri)
		b.Named = b.Named || b.def.semadexNamed(path, c.content)
	}
	for _, b := range builds {
		slices.Sort(b.Files)
	}
	return builds, failed
}

// SemadexModFiles returns the files that decide about modules and their versions.
func (d *viewDefinition) SemadexModFiles() []protocol.DocumentURI {
	var out []protocol.DocumentURI
	for mod := range d.workspaceModFiles.All() {
		out = append(out, mod, protocol.URIFromPath(filepath.Join(mod.DirPath(), "go.sum")))
	}
	if d.gowork != "" {
		out = append(out, d.gowork)
	}
	return out
}

var importsC = regexp.MustCompile(`(?m)^(?:import[ \t]+|[ \t]+)"C"`)

// withoutWork leaves a go.work file aside that names a folder without a module, as after a clone
// without the submodules: the go command loads nothing with it.
func (def *viewDefinition) withoutWork(ctx context.Context, fs file.Source) bool {
	mods, err := goWorkModules(ctx, def.gowork, fs)
	if err != nil {
		return false
	}
	for uri := range mods {
		fh, err := fs.ReadFile(ctx, uri)
		if err != nil {
			return false
		}
		if _, err := fh.Content(); errors.Is(err, os.ErrNotExist) {
			if def.envOverlay == nil {
				def.envOverlay = make(map[string]string)
			}
			def.envOverlay["GOWORK"] = "off"
			return true
		}
	}
	return false
}

// kept holds the builds that one request loaded, as it asks for each several times.
type kept struct {
	mu     sync.Mutex
	builds []*keptBuild
}

type keptBuild struct {
	def      *viewDefinition
	snapshot *Snapshot
	release  func()
}

type keptKey struct{}

// mostKept limits the memory that builds take while a request runs.
const mostKept = 32

// SemadexKeep returns a context with which SemadexIn loads each build once, until the function
// returned is called. No file may change in the meantime.
func SemadexKeep(ctx context.Context) (context.Context, func()) {
	if ctx.Value(keptKey{}) != nil {
		return ctx, func() {}
	}
	k := new(kept)
	return context.WithValue(ctx, keptKey{}, k), func() {
		k.mu.Lock()
		defer k.mu.Unlock()
		for _, b := range k.builds {
			b.release()
		}
		k.builds = nil
	}
}

// SemadexIn loads the project in another build for the time of the call; see SemadexKeep.
func (s *Session) SemadexIn(ctx context.Context, b *SemadexBuild, do func(*Snapshot) error) error {
	s.viewMu.Lock()
	for _, v := range s.views {
		if viewDefinitionsEqual(v.viewDefinition, b.def) {
			s.viewMu.Unlock()
			snapshot, release, err := v.Snapshot()
			if err != nil {
				return err
			}
			defer release()
			return do(snapshot)
		}
	}
	s.viewMu.Unlock()
	k, _ := ctx.Value(keptKey{}).(*kept)
	if k != nil {
		k.mu.Lock()
		i := slices.IndexFunc(k.builds, func(other *keptBuild) bool { return viewDefinitionsEqual(other.def, b.def) })
		var snapshot *Snapshot
		if i >= 0 {
			snapshot = k.builds[i].snapshot
		}
		k.mu.Unlock()
		if snapshot != nil {
			return do(snapshot)
		}
	}
	s.viewMu.Lock()
	v, snapshot, release := s.createView(ctx, b.def)
	s.viewMu.Unlock()
	done := func() {
		release()
		v.shutdown()
	}
	snapshot.AwaitInitialized(ctx)
	if k != nil && ctx.Err() == nil {
		k.mu.Lock()
		if len(k.builds) < mostKept {
			k.builds = append(k.builds, &keptBuild{b.def, snapshot, done})
			done = func() {}
		}
		k.mu.Unlock()
	}
	defer done()
	return do(snapshot)
}

// SemadexForget drops the text of the files in a folder from memory. They are read again when needed.
func (s *Session) SemadexForget(dir string) {
	fs := s.cache.memoizedFS
	fs.mu.Lock()
	defer fs.mu.Unlock()
	maps.DeleteFunc(fs.filesByID, func(_ robustio.FileID, files []*diskFile) bool {
		return pathutil.InDir(dir, files[0].uri.Path())
	})
}

// SemadexOtherModules returns the modules in the folder of a view that belong to none of the views,
// because no go.work file names them, each as a build of its own, or together if they have a go.work.
func (s *Session) SemadexOtherModules(ctx context.Context, v *View, views []*View) ([]*SemadexBuild, error) {
	var out []*SemadexBuild
	var defs []*viewDefinition
	for _, v := range views {
		defs = append(defs, v.viewDefinition)
	}
	root := v.Root().Path()
	err := filepath.WalkDir(root, func(path string, d iofs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		name := d.Name()
		if d.IsDir() {
			if path != root && (name == "vendor" || name == "testdata" || name == "node_modules" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")) {
				return filepath.SkipDir
			}
			return ctx.Err()
		}
		uri := protocol.URIFromPath(path)
		if name != "go.mod" || slices.ContainsFunc(defs, func(d *viewDefinition) bool { return d.workspaceModFiles.Contains(uri) }) {
			return nil
		}
		if src, err := os.ReadFile(path); err == nil && keepsOut(path, src) {
			return nil
		}
		b, err := s.semadexModule(ctx, v, uri)
		if b != nil {
			defs = append(defs, b.def)
			out = append(out, b)
		}
		return err
	})
	return out, err
}

// ErrKeptOut is why nothing of a folder with an empty go.mod loads.
var ErrKeptOut = errors.New("the empty go.mod of this folder keeps it out of every build, so only the syntax of its files is checked")

func semadexError(msg string) error {
	if msg == ErrKeptOut.Error() {
		return ErrKeptOut
	}
	return errors.New(msg)
}

// keepsOut reports whether a go.mod says nothing. Projects put such a file into a folder to keep it out
// of the module around it; it is no module itself.
func keepsOut(path string, src []byte) bool {
	f, err := modfile.Parse(path, src, nil)
	return err == nil && !slices.ContainsFunc(f.Syntax.Stmt, func(e modfile.Expr) bool {
		_, comment := e.(*modfile.CommentBlock)
		return !comment
	})
}

// SemadexNeighbours returns the other modules of the repository that use this one, or that it uses,
// from the folder where it lies: `replace example.com/lib => ../lib`. Of those it returns the ones
// with a file that is wanted.
func (s *Session) SemadexNeighbours(ctx context.Context, snapshot *Snapshot, wanted func(protocol.DocumentURI, []byte) bool) ([]*SemadexBuild, error) {
	v := snapshot.view
	if v.typ != GoModView && v.typ != GoWorkView {
		return nil, nil
	}
	root := ""
	for dir := v.Root().Path(); ; dir = filepath.Dir(dir) {
		if _, err := os.Stat(filepath.Join(dir, ".git")); err == nil {
			root = dir
			break
		}
		if dir == filepath.Dir(dir) {
			break
		}
	}
	if root == "" {
		root = v.folder.Dir.Path()
	}
	linked := make(map[string][]string) // folders of modules, both ways
	files := make(map[string][]string)  // Go files by module
	var modules []string
	err := filepath.WalkDir(root, func(path string, d iofs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		name := d.Name()
		dir := filepath.Dir(path)
		if d.IsDir() {
			if path != root && (name == "vendor" || name == "testdata" || name == "node_modules" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")) {
				return filepath.SkipDir
			}
			if _, err := os.Stat(filepath.Join(path, "go.mod")); err == nil {
				modules = append(modules, path)
			}
			return ctx.Err()
		}
		if name == "go.mod" {
			src, err := os.ReadFile(path)
			if err != nil {
				return nil
			}
			if f, err := modfile.Parse(path, src, nil); err == nil {
				for _, r := range f.Replace {
					if r.New.Version == "" {
						to := filepath.FromSlash(r.New.Path)
						if !filepath.IsAbs(to) {
							to = filepath.Join(dir, to)
						}
						linked[dir] = append(linked[dir], to)
						linked[to] = append(linked[to], dir)
					}
				}
			}
		} else if strings.HasSuffix(name, ".go") {
			// The innermost module is the last one seen above the file.
			for _, m := range slices.Backward(modules) {
				if dir == m || strings.HasPrefix(dir, m+string(filepath.Separator)) {
					files[m] = append(files[m], path)
					break
				}
			}
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	var todo []string
	seen := make(map[string]bool)
	for mod := range v.workspaceModFiles.All() {
		dir := mod.DirPath()
		seen[dir] = true
		todo = append(todo, linked[dir]...)
	}
	var out []*SemadexBuild
	covered := []*viewDefinition{v.viewDefinition}
	for len(todo) > 0 {
		dir := todo[0]
		todo = todo[1:]
		if seen[dir] {
			continue
		}
		seen[dir] = true
		todo = append(todo, linked[dir]...)
		uri := protocol.URIFromPath(filepath.Join(dir, "go.mod"))
		if slices.ContainsFunc(covered, func(d *viewDefinition) bool { return d.workspaceModFiles.Contains(uri) }) {
			continue
		}
		if !slices.ContainsFunc(files[dir], func(path string) bool {
			uri := protocol.URIFromPath(path)
			fh, err := s.ReadFile(ctx, uri)
			if err != nil {
				return false
			}
			src, err := fh.Content()
			return err == nil && wanted(uri, src)
		}) {
			continue
		}
		b, err := s.semadexModule(ctx, v, uri)
		if err != nil {
			return nil, err
		}
		if b != nil {
			covered = append(covered, b.def)
			out = append(out, b)
		}
	}
	return out, nil
}

// semadexModule returns the build of the module with that go.mod, or nil if it can't be loaded.
func (s *Session) semadexModule(ctx context.Context, v *View, uri protocol.DocumentURI) (*SemadexBuild, error) {
	folder := *v.folder
	folder.Dir = uri.Dir()
	fh, err := s.ReadFile(ctx, uri)
	if err != nil {
		return nil, err
	}
	def, err := defineView(ctx, s, &folder, fh) // for the file, or a go.work above it would be taken
	if err != nil {
		return nil, err
	}
	if !def.workspaceModFiles.Contains(uri) {
		return nil, nil
	}
	return &SemadexBuild{def: def, Module: uri.DirPath()}, nil
}

// SemadexAlone reports whether the file is a program of its own.
func SemadexAlone(ctx context.Context, fs file.Source, v *View, uri protocol.DocumentURI) bool {
	fh, err := fs.ReadFile(ctx, uri)
	if err != nil {
		return false
	}
	src, err := fh.Content()
	return err == nil && semadexAlone(buildConstraintFile(file.Go, src), v.folder.Options.StandaloneTags)
}

// semadexAlone reports whether the file is a program of its own, as with `//go:build ignore`.
func semadexAlone(content []byte, tags []string) bool {
	return slices.ContainsFunc(semadexTags(content, true), func(tag string) bool { return slices.Contains(tags, tag) })
}

// semadexTags returns the names in the build constraint of a file, with or without negated ones.
func semadexTags(content []byte, negated bool) []string {
	var tags []string
	for line := range strings.Lines(string(content)) {
		if x, err := constraint.Parse(strings.TrimSpace(line)); err == nil {
			var visit func(constraint.Expr)
			visit = func(x constraint.Expr) {
				switch x := x.(type) {
				case *constraint.AndExpr:
					visit(x.X)
					visit(x.Y)
				case *constraint.OrExpr:
					visit(x.X)
					visit(x.Y)
				case *constraint.NotExpr:
					if negated {
						visit(x.X)
					}
				case *constraint.TagExpr:
					if !slices.Contains(tags, x.Tag) {
						tags = append(tags, x.Tag)
					}
				}
			}
			visit(x)
		}
	}
	return tags
}

// flagTags returns the build tags in the value of GOFLAGS, and the other flags.
func flagTags(flags string) (tags, rest []string) {
	for _, f := range strings.Fields(flags) {
		if list, ok := strings.CutPrefix(strings.TrimPrefix(f, "-"), "-tags="); ok {
			tags = strings.Split(list, ",")
		} else if list, ok := strings.CutPrefix(f, "-tags="); ok {
			tags = strings.Split(list, ",")
		} else {
			rest = append(rest, f)
		}
	}
	return tags, rest
}

// semadexNamed reports whether the file asks for what makes this build different by name.
func (d *viewDefinition) semadexNamed(path string, content []byte) bool {
	names := semadexTags(content, false)
	names = append(names, strings.Split(strings.TrimSuffix(filepath.Base(path), ".go"), "_")[1:]...)
	tags, _ := flagTags(d.envOverlay["GOFLAGS"])
	own := len(tags) > 0 || d.envOverlay["GOOS"] == "" || d.envOverlay["GOEXPERIMENT"] != ""
	return own || slices.ContainsFunc(names, func(n string) bool {
		return n == d.GOOS() && n != d.folder.Env.GOOS || n == d.GOARCH() && n != d.folder.Env.GOARCH || n == "unix"
	})
}

// SemadexNamed reports whether the snapshot is of the usual build, or of one that the file asks for by
// name and not only with "not Linux".
func (s *Snapshot) SemadexNamed(ctx context.Context, uri protocol.DocumentURI) bool {
	if len(s.view.envOverlay) == 0 {
		return true
	}
	fh, err := s.ReadFile(ctx, uri)
	if err != nil {
		return true
	}
	src, err := fh.Content()
	return err != nil || s.view.semadexMatches(uri.Path(), constraintsAndC(file.Go, src)) && s.view.semadexNamed(uri.Path(), buildConstraintFile(file.Go, src))
}

func (d *viewDefinition) semadexFlags() string {
	if flags, ok := d.envOverlay["GOFLAGS"]; ok {
		return flags
	}
	return d.folder.Env.GOFLAGS
}

// semadexMatches is port.matches with the build tags of the view.
func (d *viewDefinition) semadexMatches(path string, content []byte) bool {
	tags, _ := flagTags(d.semadexFlags())
	for _, name := range strings.Split(d.envOverlay["GOEXPERIMENT"], ",") {
		tags = append(tags, experiment+name)
	}
	p := port{d.GOOS(), d.GOARCH()}
	return p.matchesC(path, content, tags, d.compilesC() || d.assumesC())
}

// listFlags returns what `go list` needs in this build besides the user's flags. Programs for iOS
// are position independent by default, and without cgo the go command doesn't list their imports then.
func (d *viewDefinition) listFlags() []string {
	flags := slices.Clone(d.folder.Options.BuildFlags)
	if d.envOverlay["GOOS"] == "ios" {
		flags = append(flags, "-buildmode=exe")
	}
	return flags
}

// experiment begins the tags of what GOEXPERIMENT turns on.
const experiment = "goexperiment."

// hasExperiment reports whether the Go release has the experiment that a tag stands for.
func (d *viewDefinition) hasExperiment(tag string) bool {
	name, ok := strings.CutPrefix(tag, experiment)
	if !ok {
		return false
	}
	_, err := os.Stat(filepath.Join(d.folder.Env.GOROOT, "src", "internal", "goexperiment", "exp_"+name+"_on.go"))
	return err == nil
}

// compilesC reports whether cgo and a C compiler prepare the packages that use C.
func (d *viewDefinition) compilesC() bool {
	return d.folder.Env.CGO_ENABLED != "0" && len(d.envOverlay["CGO_ENABLED"]+d.envOverlay["GOOS"]) == 0
}

// assumesC reports whether the build has files that use C, without a compiler that knows the names.
func (d *viewDefinition) assumesC() bool { return d.envOverlay["CGO_ENABLED"] == "1" }

// constraintsAndC is buildConstraintFile that also keeps whether the file uses C.
func constraintsAndC(kind file.Kind, src []byte) []byte {
	content := buildConstraintFile(kind, src)
	if kind == file.Go && importsC.Match(src) {
		content = slices.Concat(content, []byte("\nimport \"C\"\n"))
	}
	return content
}

func (p port) matchesC(path string, content []byte, tags []string, cgo bool) bool {
	return p.matchesWith(path, content, tags, cgo) && (cgo || !importsC.Match(content))
}

// semadexEnv returns the environment that puts the file in the build, with as little changed as
// possible, or nil.
func (d *viewDefinition) semadexEnv(path string, content []byte) map[string]string {
	home := port{d.folder.Env.GOOS, d.folder.Env.GOARCH}
	given, rest := flagTags(d.folder.Env.GOFLAGS)
	var own []string // tags that the project made up
	for _, tag := range semadexTags(content, true) {
		if (!semadexKnownTag(tag) || d.hasExperiment(tag)) && !slices.Contains(given, tag) {
			own = append(own, tag)
		}
	}
	sets := [][]string{nil}
	for _, tag := range own {
		sets = append(sets, []string{tag})
	}
	if len(own) > 1 {
		sets = append(sets, own)
	}
	try := func(p port, tags []string, cgo, assume bool) map[string]string {
		if !p.matchesC(path, content, slices.Concat(given, tags), cgo || assume) {
			return nil
		}
		env := make(map[string]string)
		if p != home {
			env["GOOS"], env["GOARCH"] = p.GOOS, p.GOARCH
			if !cgo && !assume && p.GOOS == runtime.GOOS && p.GOARCH == runtime.GOARCH {
				env["CGO_ENABLED"] = "0"
			}
		} else if !cgo {
			env["CGO_ENABLED"] = "0"
		}
		if assume {
			env["CGO_ENABLED"] = "1"
		}
		var experiments []string
		if value := os.Getenv("GOEXPERIMENT"); value != "" {
			experiments = strings.Split(value, ",")
		}
		tags = slices.DeleteFunc(slices.Clone(tags), func(tag string) bool {
			name, ok := strings.CutPrefix(tag, experiment)
			if ok {
				experiments = append(experiments, name)
				env["GOEXPERIMENT"] = strings.Join(experiments, ",")
			}
			return ok
		})
		if len(tags) > 0 {
			env["GOFLAGS"] = strings.Join(append(slices.Clone(rest), "-tags="+strings.Join(slices.Concat(given, tags), ",")), " ")
		}
		return env
	}
	cgo := d.folder.Env.CGO_ENABLED != "0"
	// A system with a usual processor is the likelier one to be supported by a project.
	ports := slices.Clone(preferredPorts)
	rank := func(p port) int {
		if p.GOOS == "android" && p.GOARCH != "arm64" || p.GOOS == "ios" && p.GOARCH != "amd64" {
			return 3 // the go command doesn't list the imports of a program for it without cgo
		} else if p.GOARCH == home.GOARCH {
			return 0
		} else if p.GOARCH == "amd64" || p.GOARCH == "arm64" {
			return 1
		}
		return 2
	}
	slices.SortStableFunc(ports, func(a, b port) int { return rank(a) - rank(b) })
	for _, assume := range []bool{false, true} {
		for _, tags := range sets {
			if env := try(home, tags, cgo && !assume, assume); env != nil {
				return env
			}
			for _, p := range ports {
				if p == home {
					continue
				}
				if env := try(p, tags, false, assume); env != nil {
					return env
				}
			}
		}
		if cgo && !assume {
			if env := try(home, nil, false, false); env != nil {
				return env
			}
		}
	}
	return nil
}

// semadexKnownTag reports whether the go command sets the tag by itself.
func semadexKnownTag(tag string) bool {
	switch tag {
	case "cgo", "gc", "gccgo", "unix", "ignore", "nobuild",
		// Other compilers, with a runtime of their own.
		"tinygo", "tamago", "noos", "tailscale_go", "compiler_bootstrap",
		// Systems and processors that Go knows by name only.
		"hurd", "nacl", "zos", "amd64p32", "arm64be", "armbe", "mips64p32", "mips64p32le", "ppc", "riscv", "s390", "sparc", "sparc64":
		return true
	}
	if strings.HasPrefix(tag, "go1.") || strings.HasPrefix(tag, "goexperiment.") {
		return true
	}
	return slices.ContainsFunc(preferredPorts, func(p port) bool { return p.GOOS == tag || p.GOARCH == tag })
}

// SemadexTogether reports whether a build can have both files of a folder. Their names matter too.
func SemadexTogether(ctx context.Context, s *Snapshot, a, b protocol.DocumentURI) bool {
	var contents [2][]byte
	var own []string // tags that the project made up
	for i, uri := range []protocol.DocumentURI{a, b} {
		fh, err := s.ReadFile(ctx, uri)
		if err != nil {
			return true
		}
		if contents[i], err = fh.Content(); err != nil {
			return true
		}
		contents[i] = buildConstraintFile(s.FileKind(fh), contents[i])
		for _, tag := range semadexTags(contents[i], true) {
			if (!semadexKnownTag(tag) || strings.HasPrefix(tag, experiment)) && !slices.Contains(own, tag) {
				own = append(own, tag)
			}
		}
	}
	if len(own) > 4 {
		return true // too many to try
	}
	for set := range 1 << len(own) {
		var tags []string
		for i, tag := range own {
			if set&(1<<i) != 0 {
				tags = append(tags, tag)
			}
		}
		for _, p := range preferredPorts {
			for _, cgo := range []bool{true, false} {
				if p.matchesWith(a.Path(), contents[0], tags, cgo) && p.matchesWith(b.Path(), contents[1], tags, cgo) {
					return true
				}
			}
		}
	}
	return false
}

// withoutCgo keeps the go command from calling a C compiler that isn't there.
func (d *viewDefinition) withoutCgo() []string {
	if d.assumesC() {
		return []string{"CGO_ENABLED=0"}
	}
	return nil
}

var constraintLine = regexp.MustCompile(`(?m)^//[ \t]*(?:go:build|\+build)[ \t].*$`)

// assumingC makes the go command, which must not run cgo, list the files that use C, by hiding that
// they do. Only the go command sees these contents.
func (s *Snapshot) assumingC(overlay map[string][]byte) map[string][]byte {
	def := s.view.viewDefinition
	if !def.assumesC() {
		return overlay
	}
	real := *def
	real.envOverlay = maps.Clone(def.envOverlay)
	real.envOverlay["CGO_ENABLED"] = "0"
	folders := make(map[string]map[string][]byte)
	usesC := make(map[string]bool)
	for mod := range s.view.workspaceModFiles.All() {
		filepath.WalkDir(mod.DirPath(), func(path string, d iofs.DirEntry, err error) error {
			if err != nil {
				return nil
			}
			name := d.Name()
			if d.IsDir() {
				if path != mod.DirPath() && (name == "node_modules" || strings.HasPrefix(name, ".")) {
					return iofs.SkipDir
				}
				return nil
			}
			if filepath.Ext(name) != ".go" {
				return nil
			}
			src, ok := overlay[path]
			if !ok {
				if src, err = os.ReadFile(path); err != nil {
					return nil
				}
			}
			dir := filepath.Dir(path)
			if folders[dir] == nil {
				folders[dir] = make(map[string][]byte)
			}
			folders[dir][path] = src
			usesC[dir] = usesC[dir] || importsC.Match(src) && def.semadexMatches(path, constraintsAndC(file.Go, src))
			return nil
		})
	}
	if overlay == nil {
		overlay = make(map[string][]byte)
	}
	for dir := range usesC {
		if !usesC[dir] {
			continue
		}
		for path, src := range folders[dir] {
			content := constraintsAndC(file.Go, src)
			plain := constraintLine.ReplaceAll(src, []byte("//"))
			if def.semadexMatches(path, content) {
				overlay[path] = importsC.ReplaceAllFunc(plain, func(m []byte) []byte {
					return bytes.Replace(m, []byte(`"C"`), []byte(`_ "unsafe"`), 1)
				})
			} else if real.semadexMatches(path, content) {
				overlay[path] = slices.Concat([]byte("//go:build ignore\n\n"), plain)
			}
		}
	}
	return overlay
}

// assumeFor makes the build assume C if the second file, which uses it, is only then in the build,
// and the first one is also.
func (d *viewDefinition) assumeFor(path string, content []byte, user string, uses []byte) bool {
	if d.compilesC() || d.assumesC() || len(d.envOverlay) == 0 {
		return false
	}
	with := *d
	with.envOverlay = maps.Clone(d.envOverlay)
	with.envOverlay["CGO_ENABLED"] = "1"
	if !with.semadexMatches(user, uses) || !with.semadexMatches(path, content) {
		return false
	}
	d.envOverlay = with.envOverlay
	return true
}

// assumeC makes the build of a file assume C if other files of its module use it there.
func (d *viewDefinition) assumeC(ctx context.Context, fs file.Source, uri protocol.DocumentURI, content []byte) {
	if d.compilesC() || d.assumesC() || len(d.envOverlay) == 0 {
		return
	}
	mod, err := findRootPattern(ctx, uri.Dir(), "go.mod", fs)
	if err != nil || mod == "" {
		return
	}
	filepath.WalkDir(mod.DirPath(), func(path string, e iofs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		name := e.Name()
		if e.IsDir() {
			if path != mod.DirPath() && (name == "vendor" || name == "testdata" || name == "node_modules" || strings.HasPrefix(name, ".") || strings.HasPrefix(name, "_")) {
				return filepath.SkipDir
			}
			return ctx.Err()
		}
		if filepath.Ext(name) != ".go" {
			return nil
		}
		fh, err := fs.ReadFile(ctx, protocol.URIFromPath(path))
		if err != nil {
			return nil
		}
		if src, err := fh.Content(); err == nil && importsC.Match(src) && d.assumeFor(uri.Path(), content, path, constraintsAndC(file.Go, src)) {
			return filepath.SkipAll
		}
		return nil
	})
}

// SemadexForeign reports whether a file is in a module that this build leaves out, and in no package
// it uses of that module. To look for its metadata would run go list each time, only to find none.
func (s *Snapshot) SemadexForeign(ctx context.Context, uri protocol.DocumentURI) bool {
	s.mu.Lock()
	known := len(s.meta.ForFile[uri]) > 0
	s.mu.Unlock()
	if known || len(s.view.workspaceModFiles) == 0 {
		return false
	}
	mod, err := findRootPattern(ctx, uri.Dir(), "go.mod", s)
	return err == nil && mod != "" && !s.view.workspaceModFiles.Contains(mod)
}

// SemadexChosenTags returns the build tags that the build has beyond those of the user.
func (v *View) SemadexChosenTags() []string {
	flags, ok := v.envOverlay["GOFLAGS"]
	if !ok {
		return nil
	}
	tags, _ := flagTags(flags)
	given, _ := flagTags(v.folder.Env.GOFLAGS)
	return slices.DeleteFunc(tags, func(tag string) bool { return slices.Contains(given, tag) })
}

// SemadexMakesRoom reports whether the package has a file that is left out with one of the tags.
func (s *Snapshot) SemadexMakesRoom(ctx context.Context, mp *metadata.Package, tags []string) bool {
	for _, uri := range mp.IgnoredFiles {
		fh, err := s.ReadFile(ctx, uri)
		if err != nil {
			continue
		}
		src, err := fh.Content()
		if err != nil {
			continue
		}
		content := buildConstraintFile(file.Go, src)
		with := semadexTags(content, false)
		for _, tag := range semadexTags(content, true) {
			if slices.Contains(tags, tag) && !slices.Contains(with, tag) {
				return true
			}
		}
	}
	return false
}

// SemadexIncomplete reports whether the build has a tag for which the project makes room but has
// nothing to fill it, such as the parts of an edition that is not public.
func (s *Snapshot) SemadexIncomplete(ctx context.Context) bool {
	tags := s.view.SemadexChosenTags()
	if len(tags) == 0 {
		return false
	}
	all, err := s.WorkspaceMetadata(ctx)
	if err != nil {
		return false
	}
	gaps, filled := 0, 0
	seen := make(map[PackagePath]bool)
	for _, mp := range all {
		if seen[mp.PkgPath] || len(mp.IgnoredFiles) == 0 {
			continue
		}
		seen[mp.PkgPath] = true
		if !s.SemadexMakesRoom(ctx, mp, tags) {
			continue
		}
		gaps++
		for _, uri := range mp.CompiledGoFiles {
			if fh, err := s.ReadFile(ctx, uri); err == nil {
				if src, err := fh.Content(); err == nil && slices.ContainsFunc(semadexTags(buildConstraintFile(file.Go, src), false), func(tag string) bool { return slices.Contains(tags, tag) }) {
					filled++
					break
				}
			}
		}
	}
	return gaps > 2*filled
}

// semadexGone reports whether the package is not there. When it is asked for by its path, as after
// its last file was deleted, go/packages gives it the file that imports it, where the error is.
func semadexGone(pkg *packages.Package) bool {
	return pkg.Name == "" && len(pkg.GoFiles) == 1 && slices.ContainsFunc(pkg.Errors, func(e packages.Error) bool {
		return strings.Contains(e.Msg, pkg.PkgPath)
	})
}
