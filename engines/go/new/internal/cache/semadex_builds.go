// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"context"
	"go/build/constraint"
	"io/fs"
	"path/filepath"
	"regexp"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A SemadexBuild is the project for another system or with other build tags.
type SemadexBuild struct {
	Files []protocol.DocumentURI // that are not in the build asked about
	Env   []string               // what makes it differ from the usual one
	Named bool                   // a file asks for its system or tags by name, not only for "not Linux"
	cgo   map[string]bool        // folders that need a C compiler for that system
	def   *viewDefinition
}

// NeedsC reports whether the package, or one it imports, has files that only a C compiler for the
// system of the build could prepare. Without them much seems to be missing.
func (b *SemadexBuild) NeedsC(snapshot *Snapshot, id PackageID) bool {
	if len(b.cgo) == 0 {
		return false
	}
	seen := make(map[PackageID]bool)
	var needs func(PackageID) bool
	needs = func(id PackageID) bool {
		if seen[id] {
			return false
		}
		seen[id] = true
		mp := snapshot.Metadata(id)
		if mp == nil {
			return false
		}
		for _, uri := range mp.CompiledGoFiles {
			if b.cgo[uri.DirPath()] {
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
	for mod := range view.workspaceModFiles.All() {
		root := mod.DirPath()
		err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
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
			content := buildConstraintFile(file.Go, src)
			if view.semadexMatches(path, content) || semadexAlone(content, view.folder.Options.StandaloneTags) || !wanted(uri, src) {
				return nil
			}
			add := func(b *SemadexBuild) {
				if _, abroad := b.def.envOverlay["GOOS"]; abroad && importsC.Match(src) {
					needC[path] = content
					return
				}
				b.Files = append(b.Files, uri)
				b.Named = b.Named || b.def.semadexNamed(path, content)
			}
			for _, b := range builds {
				if b.def.semadexMatches(path, content) {
					add(b)
					return nil
				}
			}
			def := *view.viewDefinition
			def.envOverlay = nil
			if !def.semadexMatches(path, content) {
				if def.envOverlay = def.semadexEnv(path, content); def.envOverlay == nil {
					return nil // nothing we know of builds it
				}
			}
			builds = append(builds, &SemadexBuild{Env: def.EnvOverlay(), def: &def})
			add(builds[len(builds)-1])
			return nil
		})
		if err != nil {
			failed = err
		}
	}
	for _, b := range builds {
		slices.Sort(b.Files)
		b.cgo = make(map[string]bool)
		for path, content := range needC {
			if _, abroad := b.def.envOverlay["GOOS"]; abroad && b.def.semadexMatches(path, content) {
				b.cgo[filepath.Dir(path)] = true
			}
		}
	}
	return slices.DeleteFunc(builds, func(b *SemadexBuild) bool { return len(b.Files) == 0 }), failed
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

// SemadexIn loads the project in another build for the time of the call.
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
	v, snapshot, release := s.createView(ctx, b.def)
	s.viewMu.Unlock()
	defer v.shutdown()
	defer release()
	snapshot.AwaitInitialized(ctx)
	return do(snapshot)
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
	own := len(tags) > 0 || d.envOverlay["CGO_ENABLED"] != "" || len(d.envOverlay) == 0
	return own || slices.ContainsFunc(names, func(n string) bool {
		return n == d.GOOS() && n != d.folder.Env.GOOS || n == d.GOARCH() && n != d.folder.Env.GOARCH || n == "unix"
	})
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
	p := port{d.GOOS(), d.GOARCH()}
	home := port{d.folder.Env.GOOS, d.folder.Env.GOARCH}
	return p.matchesWith(path, content, tags, d.folder.Env.CGO_ENABLED != "0" && d.envOverlay["CGO_ENABLED"] != "0" && p == home)
}

// semadexEnv returns the environment that puts the file in the build, with as little changed as
// possible, or nil.
func (d *viewDefinition) semadexEnv(path string, content []byte) map[string]string {
	home := port{d.folder.Env.GOOS, d.folder.Env.GOARCH}
	given, rest := flagTags(d.folder.Env.GOFLAGS)
	var own []string // tags that the project made up
	for _, tag := range semadexTags(content, true) {
		if !semadexKnownTag(tag) && !slices.Contains(given, tag) {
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
	try := func(p port, tags []string, cgo bool) map[string]string {
		if !p.matchesWith(path, content, slices.Concat(given, tags), cgo) {
			return nil
		}
		env := make(map[string]string)
		if p != home {
			env["GOOS"], env["GOARCH"] = p.GOOS, p.GOARCH
		} else if !cgo {
			env["CGO_ENABLED"] = "0"
		}
		if len(tags) > 0 {
			env["GOFLAGS"] = strings.Join(append(slices.Clone(rest), "-tags="+strings.Join(slices.Concat(given, tags), ",")), " ")
		}
		return env
	}
	cgo := d.folder.Env.CGO_ENABLED != "0"
	// A system with a usual processor is the likelier one to be supported by a project.
	ports := slices.Clone(preferredPorts)
	rank := func(p port) int {
		if p.GOARCH == home.GOARCH {
			return 0
		} else if p.GOARCH == "amd64" || p.GOARCH == "arm64" {
			return 1
		}
		return 2
	}
	slices.SortStableFunc(ports, func(a, b port) int { return rank(a) - rank(b) })
	for _, tags := range sets {
		if env := try(home, tags, cgo); env != nil {
			return env
		}
		for _, p := range ports {
			if p == home {
				continue
			}
			if env := try(p, tags, false); env != nil {
				return env
			}
		}
	}
	if cgo {
		return try(home, nil, false)
	}
	return nil
}

// semadexKnownTag reports whether the go command sets the tag by itself.
func semadexKnownTag(tag string) bool {
	switch tag {
	case "cgo", "gc", "gccgo", "unix", "ignore",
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
			if !semadexKnownTag(tag) && !slices.Contains(own, tag) {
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
