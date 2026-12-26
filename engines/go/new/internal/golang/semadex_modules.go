// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"go/parser"
	"go/token"
	"maps"
	"path/filepath"
	"slices"
	"strings"

	"golang.org/x/mod/modfile"
	"golang.org/x/mod/module"
	"golang.org/x/mod/semver"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
)

// Packages that move to another module of the project need its go.mod to require what they import.
// Modules of the project itself need that only without a go.work file, which names them.

// crossing adds what modules need when one file moves between them.
func (m *mover) crossing(snapshot *cache.Snapshot, uri, dest protocol.DocumentURI) error {
	root, _ := m.module(uri.DirPath())
	newRoot, _ := m.module(dest.DirPath())
	if root == newRoot || newRoot == "" {
		return nil
	}
	if err := m.requirements(snapshot, []protocol.DocumentURI{uri}, newRoot); err != nil {
		return err
	}
	newPath := importPath(newRoot, m.mods[newRoot], dest.DirPath())
	for _, u := range slices.Sorted(maps.Keys(m.after)) {
		if u == uri || !strings.HasSuffix(u.Path(), ".go") || !bytes.Contains(m.text(u), []byte(`"`+newPath+`"`)) {
			continue
		}
		if user, _ := m.module(u.DirPath()); user != "" && user != newRoot {
			if err := m.requireLocal(user, newRoot); err != nil {
				return err
			}
		}
	}
	return nil
}

// requirements makes the module in newRoot require what the files import, directly or not, in the
// versions that they are used with now.
func (m *mover) requirements(snapshot *cache.Snapshot, files []protocol.DocumentURI, newRoot string) error {
	direct := make(map[string]bool)
	modules := make(map[string]*metadata.Package) // by path, one package of each
	seen := make(map[metadata.PackageID]bool)
	var visit func(mp *metadata.Package)
	visit = func(mp *metadata.Package) {
		if mp == nil || seen[mp.ID] {
			return
		}
		seen[mp.ID] = true
		if mp.Module != nil {
			modules[mp.Module.Path] = mp
		}
		for _, id := range mp.DepsByPkgPath {
			visit(snapshot.Metadata(id))
		}
	}
	for _, uri := range files {
		mps, err := snapshot.MetadataForFile(m.ctx, uri, false)
		if err != nil {
			return err
		}
		if len(mps) == 0 {
			continue
		}
		pgf, err := parseImports(m.ctx, snapshot, uri)
		if err != nil {
			return err
		}
		for _, imp := range pgf {
			dep := snapshot.Metadata(mps[0].DepsByImpPath[imp])
			if dep != nil && slices.ContainsFunc(dep.CompiledGoFiles, func(u protocol.DocumentURI) bool { return slices.Contains(files, u) }) {
				continue // moves too
			}
			visit(dep)
			if dep != nil && dep.Module != nil {
				direct[dep.Module.Path] = true
			}
		}
	}
	oldRoot, oldMod := m.module(files[0].DirPath())
	for _, uri := range files {
		// What was in the same package is imported now.
		file, _ := parser.ParseFile(token.NewFileSet(), "", m.text(uri), parser.ImportsOnly)
		if file == nil || oldRoot == newRoot {
			continue
		}
		for _, i := range file.Imports {
			if string(metadata.UnquoteImportPath(i)) == importPath(oldRoot, oldMod, uri.DirPath()) {
				if err := m.requireLocal(newRoot, oldRoot); err != nil {
					return err
				}
			}
		}
	}
	var sums []string // of go.sum
	for _, path := range slices.Sorted(maps.Keys(modules)) {
		mod := modules[path].Module
		if path == m.mods[newRoot] {
			continue
		}
		if mod.Main || mod.Version == "" {
			if dir := filepath.Dir(mod.GoMod); direct[path] && mod.GoMod != "" {
				if err := m.requireLocal(newRoot, dir); err != nil {
					return err
				}
			}
			continue
		}
		added, err := m.require(newRoot, path, mod.Version, !direct[path])
		if err != nil {
			return err
		}
		if mod.Replace != nil {
			if err := m.replace(newRoot, path, mod.Replace.Path, mod.Replace.Version); err != nil {
				return err
			}
			path, mod = mod.Replace.Path, mod.Replace
			if mod.Version == "" {
				continue // a folder
			}
		}
		if added {
			sums = append(sums, path+" "+mod.Version+" ")
		}
	}
	if len(sums) == 0 {
		return nil
	}
	// The go command also reads the go.mod files of modules that no package comes from.
	target := protocol.URIFromPath(filepath.Join(newRoot, "go.sum"))
	have := m.text(target)
	known := make(map[string]bool)
	lines := strings.SplitAfter(string(have), "\n")
	for _, l := range lines {
		known[strings.TrimSpace(l)] = true
	}
	var extra []string
	for _, name := range []string{filepath.Join(oldRoot, "go.sum"), filepath.Join(filepath.Dir(snapshot.View().GoWork().Path()), "go.work.sum")} {
		if snapshot.View().GoWork() == "" && filepath.Base(name) == "go.work.sum" {
			continue
		}
		for l := range strings.Lines(string(m.text(protocol.URIFromPath(name)))) {
			l = strings.TrimSpace(l)
			if !known[l] && (strings.Contains(l, "/go.mod h1:") || slices.ContainsFunc(sums, func(s string) bool { return strings.HasPrefix(l, s) })) {
				known[l] = true
				extra = append(extra, l+"\n")
			}
		}
	}
	if len(extra) > 0 {
		lines = append(slices.DeleteFunc(lines, func(l string) bool { return l == "" }), extra...)
		slices.Sort(lines)
		m.after[target] = []byte(strings.Join(lines, ""))
	}
	return nil
}

func parseImports(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI) (out []metadata.ImportPath, err error) {
	fh, err := snapshot.ReadFile(ctx, uri)
	if err != nil {
		return nil, err
	}
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Header)
	if err != nil {
		return nil, err
	}
	for _, i := range pgf.File.Imports {
		out = append(out, metadata.UnquoteImportPath(i))
	}
	return out, nil
}

// editMod changes the go.mod file in a folder.
func (m *mover) editMod(root string, edit func(f *modfile.File) (bool, error)) error {
	uri := protocol.URIFromPath(filepath.Join(root, "go.mod"))
	f, err := modfile.Parse(uri.Path(), m.text(uri), nil)
	if err != nil {
		return err
	}
	if changed, err := edit(f); err != nil || !changed {
		return err
	}
	f.Cleanup()
	after, err := f.Format()
	if err == nil {
		m.after[uri] = after
	}
	return err
}

// require makes a module require another in at least the version. It reports whether it did not yet.
func (m *mover) require(root, path, version string, indirect bool) (added bool, err error) {
	err = m.editMod(root, func(f *modfile.File) (bool, error) {
		for _, r := range f.Require {
			if r.Mod.Path != path {
				continue
			}
			if semver.Compare(r.Mod.Version, version) >= 0 && (indirect || !r.Indirect) {
				return false, nil
			}
			added = semver.Compare(r.Mod.Version, version) < 0
			if !added {
				version = r.Mod.Version
			}
			indirect = indirect && r.Indirect
			reqs := slices.Clone(f.Require)
			for i, q := range reqs {
				if q == r {
					reqs[i] = &modfile.Require{Mod: r.Mod, Indirect: indirect}
					reqs[i].Mod.Version = version
				}
			}
			f.SetRequireSeparateIndirect(reqs)
			return true, nil
		}
		added = true
		reqs := append(slices.Clone(f.Require), &modfile.Require{Mod: module.Version{Path: path, Version: version}, Indirect: indirect})
		f.SetRequireSeparateIndirect(reqs)
		return true, nil
	})
	return added, err
}

func (m *mover) replace(root, path, to, version string) error {
	if version == "" && !filepath.IsAbs(to) {
		// The path was relative to the module that said so.
		oldRoot, _ := m.module(filepath.Dir(m.from))
		rel, err := filepath.Rel(root, filepath.Join(oldRoot, filepath.FromSlash(to)))
		if err != nil {
			return err
		}
		to = localPath(rel)
	}
	return m.editMod(root, func(f *modfile.File) (bool, error) {
		if slices.ContainsFunc(f.Replace, func(r *modfile.Replace) bool { return r.Old.Path == path }) {
			return false, nil
		}
		return true, f.AddReplace(path, "", to, version)
	})
}

func localPath(rel string) string {
	rel = filepath.ToSlash(rel)
	if rel == "." || rel == ".." || strings.HasPrefix(rel, "../") {
		return rel
	}
	return "./" + rel
}

// requireLocal makes a module of the project find another one of the project.
func (m *mover) requireLocal(root, other string) error {
	if root == other || m.snapshot.View().GoWork() != "" {
		return nil
	}
	_, path := m.module(other)
	version := "v0.0.0"
	if i := strings.LastIndex(path, "/v"); i >= 0 && majorVersion.MatchString(path[i+1:]) {
		version = path[i+1:] + ".0.0"
	}
	if _, err := m.require(root, path, version, false); err != nil {
		return err
	}
	rel, err := filepath.Rel(root, other)
	if err != nil {
		return err
	}
	return m.editMod(root, func(f *modfile.File) (bool, error) {
		if slices.ContainsFunc(f.Replace, func(r *modfile.Replace) bool { return r.Old.Path == path }) {
			return false, nil
		}
		return true, f.AddReplace(path, "", localPath(rel), "")
	})
}
