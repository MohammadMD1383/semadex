// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"archive/tar"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"go/types"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"

	"golang.org/x/exp/apidiff"
	"golang.org/x/mod/module"
	"golang.org/x/tools/go/packages"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/golang"
)

type apiChange struct {
	Package string   `json:"package"`
	Name    string   `json:"name,omitempty"`
	What    string   `json:"what"`
	Breaks  bool     `json:"breaks"`
	Uses    []string `json:"uses,omitempty"`

	short string // the package's name
	grows bool   // an interface got a method
}

func (c apiChange) String() string {
	switch {
	case c.Name == "":
		return fmt.Sprintf("package %s: %s", c.Package, c.What)
	default:
		return fmt.Sprintf("%s.%s: %s", c.short, c.Name, c.What)
	}
}

// apiTask compares what two versions of a module offer to others.
func (s *server) apiTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	const usage = "use MODULE[@VERSION] [VERSION] [--used], or [--since COMMIT] for this module"
	var words []string
	since, used := "", false
	for i := 0; i < len(args); i++ {
		a := args[i]
		v, isSince := strings.CutPrefix(a, "--since=")
		switch {
		case isSince:
			since = v
		case a == "--since" && i+1 < len(args):
			i++
			since = args[i]
		case a == "--used":
			used = true
		case strings.HasPrefix(a, "-"):
			return nil, fmt.Errorf("unknown option %s; %s", a, usage)
		default:
			words = append(words, a)
		}
	}
	if len(words) > 2 || len(words) > 0 && since != "" || strings.HasPrefix(since, "-") {
		return nil, errors.New(usage)
	}
	views := s.usualViews()
	if len(views) == 0 {
		return nil, errors.New("no Go project is open")
	}
	root := views[0].Root().Path()
	tmp, err := os.MkdirTemp("", "semadex-api-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(tmp)

	var old, now *apiModule
	if len(words) == 0 {
		if since == "" {
			out, err := output(ctx, cwd, "git", "describe", "--tags", "--abbrev=0")
			if err != nil {
				return nil, fmt.Errorf("git knows no tag to compare with (%w); name a commit with --since", err)
			}
			since = strings.TrimSpace(string(out))
		}
		mod, err := output(ctx, cwd, "go", "env", "GOMOD")
		if err != nil {
			return nil, err
		}
		dir := filepath.Dir(strings.TrimSpace(string(mod)))
		if dir == "." || dir == filepath.Dir(os.DevNull) {
			return nil, errors.New("there is no go.mod here; go to the folder of a module")
		}
		if now, err = loadAPI(ctx, dir, "./..."); err != nil {
			return nil, err
		}
		if err := checkout(ctx, dir, since, tmp); err != nil {
			return nil, err
		}
		if old, err = loadAPI(ctx, tmp, "./..."); err != nil {
			return nil, err
		}
		old.version, now.version = since, "now"
	} else {
		name, version, _ := strings.Cut(words[0], "@")
		from := ""
		if len(words) == 2 {
			from, version = version, strings.TrimPrefix(words[1], "@")
			if i := strings.IndexByte(version, '@'); i > 0 {
				version = version[i:] // module@v2, as the first is written
				version = version[1:]
			}
		}
		target := name
		if version == "" {
			version = "latest"
		}
		if from == "" {
			var m struct {
				Path, Version string
				Main          bool
				Replace       *struct{ Path, Version string }
			}
			out, err := output(ctx, root, "go", "list", "-mod=readonly", "-m", "-json", name)
			if err != nil {
				return nil, fmt.Errorf("%s is not used by this project, so name two versions: %s@v1.0.0 v1.1.0 (%w)", name, name, err)
			}
			if err := json.Unmarshal(out, &m); err != nil {
				return nil, err
			}
			if m.Main {
				return nil, fmt.Errorf("%s is this project; use --since COMMIT", name)
			}
			from = m.Version
			if r := m.Replace; r != nil {
				if r.Version == "" {
					return nil, fmt.Errorf("%s is replaced by the folder %s; name two versions", name, r.Path)
				}
				name, from = r.Path, r.Version
			}
		}
		// v2 of a module has another path.
		if prefix, _, ok := module.SplitPathVersion(name); ok && !strings.HasPrefix(name, "gopkg.in/") && strings.HasPrefix(version, "v") {
			major, _, _ := strings.Cut(version, ".")
			if major == "v0" || major == "v1" {
				target = prefix
			} else if !strings.HasSuffix(version, "+incompatible") {
				if _, err := output(ctx, tmp, "go", "list", "-mod=mod", "-m", prefix+"/"+major+"@"+version); err == nil {
					target = prefix + "/" + major
				}
			}
		} else {
			target = name
		}
		type result struct {
			m   *apiModule
			err error
		}
		load := func(name, version, dir string) chan result {
			c := make(chan result, 1)
			go func() {
				m, err := loadRelease(ctx, name, version, filepath.Join(tmp, dir))
				c <- result{m, err}
			}()
			return c
		}
		a, b := load(name, from, "old"), load(target, version, "new")
		x, y := <-a, <-b
		if err := errors.Join(x.err, y.err); err != nil {
			return nil, err
		}
		old, now = x.m, y.m
	}

	changes := []apiChange{}
	paths := make(map[string]bool)
	for rel, p := range old.packages {
		q := now.packages[rel]
		if q == nil {
			changes = append(changes, apiChange{Package: p.Path(), What: "removed", Breaks: true})
			paths[p.Path()] = true
			continue
		}
		report := apidiff.ModuleChanges(&apidiff.Module{Path: old.path, Packages: []*types.Package{p}}, &apidiff.Module{Path: now.path, Packages: []*types.Package{q}})
		for _, c := range report.Changes {
			name, what, ok := strings.Cut(c.Message, ": ")
			if !ok {
				name, what = "", c.Message
			}
			name = strings.Replace(name, "./"+rel+".", "", 1)
			name = strings.NewReplacer("(*", "", "(", "", ")", "").Replace(name)
			owner, _, member := strings.Cut(name, ".")
			grows := false
			if o := p.Scope().Lookup(owner); member && what == "added" && !c.Compatible && o != nil && types.IsInterface(o.Type()) {
				what, grows = "added to the interface, so types that implement it need it", true
			}
			changes = append(changes, apiChange{Package: p.Path(), Name: name, short: p.Name(), What: what, Breaks: !c.Compatible, grows: grows})
			if !c.Compatible {
				paths[p.Path()] = true
			}
		}
	}
	for rel, q := range now.packages {
		if old.packages[rel] == nil {
			changes = append(changes, apiChange{Package: q.Path(), What: "added"})
		}
	}
	slices.SortStableFunc(changes, func(a, b apiChange) int {
		if a.Package != b.Package {
			return strings.Compare(a.Package, b.Package)
		}
		return strings.Compare(a.Name, b.Name)
	})
	imported := false
	if len(words) > 0 && len(paths) > 0 {
		for _, v := range views {
			snapshot, release, err := v.Snapshot()
			if err != nil {
				return nil, err
			}
			uses, err := golang.SemadexLibraryUses(ctx, snapshot, paths)
			release()
			if err != nil {
				return nil, err
			}
			imported = imported || len(uses) > 0
			for i, c := range changes {
				if !c.Breaks {
					continue
				}
				at := uses[c.Package][c.Name]
				if c.grows {
					owner, _, _ := strings.Cut(c.Name, ".")
					at = uses[c.Package]["implements "+owner]
				}
				if c.Name == "" {
					for name, list := range uses[c.Package] {
						if !strings.HasPrefix(name, "implements ") {
							at = append(at, list...)
						}
					}
				}
				for _, p := range at {
					place := fmt.Sprintf("%s:%d", relative(cwd, p.Path), p.Line)
					if !slices.Contains(changes[i].Uses, place) {
						changes[i].Uses = append(changes[i].Uses, place)
					}
				}
			}
		}
	}

	var here, breaks, added []apiChange
	for _, c := range changes {
		switch {
		case c.Breaks && len(c.Uses) > 0:
			here = append(here, c)
		case c.Breaks:
			breaks = append(breaks, c)
		default:
			added = append(added, c)
		}
	}
	var text strings.Builder
	title := old.path
	if len(words) == 0 {
		title += " since " + old.version
	} else {
		title += " " + old.version + " to "
		if now.path != old.path {
			title += now.path + " "
		}
		title += now.version
	}
	n := len(here) + len(breaks)
	if n == 0 {
		fmt.Fprintf(&text, "%s: nothing that breaks callers, %s.\n", title, plural(len(added), "addition", "additions"))
	} else {
		fmt.Fprintf(&text, "%s: %s callers", title, plural(n, "change breaks", "changes break"))
		if len(words) > 0 {
			fmt.Fprintf(&text, ", %d of them used here", len(here))
		}
		fmt.Fprintf(&text, "; %s.\n", plural(len(added), "addition", "additions"))
	}
	if len(words) > 0 && len(paths) > 0 && !imported {
		text.WriteString("No code here uses a package of it that changed. If some should, `semadex check` says why the import fails.\n")
	}
	if now.path != old.path {
		fmt.Fprintf(&text, "Its import path is another: %s.\n", now.path)
	}
	for _, note := range slices.Concat(old.notes, now.notes) {
		text.WriteString(note + "\n")
	}
	list := func(heading string, list []apiChange, most int) {
		if len(list) == 0 {
			return
		}
		fmt.Fprintf(&text, "%s (%d):\n", heading, len(list))
		for i, c := range list {
			if i == most {
				fmt.Fprintf(&text, "  and %d more, which JSON output lists\n", len(list)-i)
				break
			}
			fmt.Fprintf(&text, "  %s\n", c)
			if len(c.Uses) > 0 {
				shown, more := c.Uses, ""
				if len(shown) > 5 {
					shown, more = shown[:5], fmt.Sprintf(" and %d more", len(shown)-5)
				}
				fmt.Fprintf(&text, "    %s%s\n", strings.Join(shown, ", "), more)
			}
		}
	}
	if len(words) > 0 {
		list("Breaks callers, used here", here, mostShown)
	}
	if !used {
		heading := "Breaks callers"
		if len(words) > 0 {
			heading += ", not used here"
		}
		list(heading, breaks, mostShown/2)
		list("Added, or changed without harm", added, 20)
	} else if len(here) == 0 {
		text.WriteString("Nothing that breaks is used here.\n")
	}
	return &taskAnswer{true, text.String(), map[string]any{"module": old.path, "from": old.version, "to": now.version, "new_path": now.path, "changes": changes}}, nil
}

func output(ctx context.Context, dir, name string, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "PWD="+dir)
	out, err := cmd.Output()
	if e, ok := err.(*exec.ExitError); ok {
		return nil, errors.New(strings.Join(lastLines(e.Stderr, 3), " "))
	}
	return out, err
}

// An apiModule has the packages that others can import, by their path in the module.
type apiModule struct {
	path, version string
	packages      map[string]*types.Package
	notes         []string
}

// loadRelease loads a published version of a module, with the libraries it asks for itself.
func loadRelease(ctx context.Context, name, version, dir string) (*apiModule, error) {
	if err := os.MkdirAll(dir, 0o777); err != nil {
		return nil, err
	}
	mod := filepath.Join(dir, "go.mod")
	const head = "module semadex.invalid/api\n"
	if err := os.WriteFile(mod, []byte(head), 0o666); err != nil {
		return nil, err
	}
	out, err := output(ctx, dir, "go", "list", "-mod=mod", "-m", "-f", "{{.Version}}", name+"@"+version)
	if err != nil {
		return nil, fmt.Errorf("%s@%s can't be loaded: %w", name, version, err)
	}
	version = strings.TrimSpace(string(out))
	// What it asks for could ask for a newer version of it.
	text := fmt.Sprintf("%s\nrequire %s %s\n\nreplace %[2]s => %[2]s %[3]s\n", head, name, version)
	if err := os.WriteFile(mod, []byte(text), 0o666); err != nil {
		return nil, err
	}
	m, err := loadAPI(ctx, dir, name+"/...")
	if err != nil {
		return nil, err
	}
	m.version = version
	return m, nil
}

func loadAPI(ctx context.Context, dir, pattern string) (*apiModule, error) {
	list, err := packages.Load(&packages.Config{
		Context: ctx,
		Dir:     dir,
		Env:     append(os.Environ(), "GOFLAGS="+strings.TrimSpace(os.Getenv("GOFLAGS")+" -mod=mod"), "GOWORK=off", "PWD="+dir),
		Mode:    packages.NeedName | packages.NeedTypes | packages.NeedImports | packages.NeedDeps | packages.NeedModule | packages.NeedExportFile,
	}, pattern)
	if err != nil {
		return nil, err
	}
	m := &apiModule{packages: make(map[string]*types.Package)}
	broken := []string{}
	for _, p := range list {
		if p.Module == nil {
			continue
		}
		m.path = p.Module.Path
		rel := strings.TrimPrefix(strings.TrimPrefix(p.PkgPath, m.path), "/")
		if p.Name == "main" || slices.ContainsFunc(strings.Split(rel, "/"), func(part string) bool { return part == "internal" || part == "testdata" || part == "vendor" }) {
			continue
		}
		if p.Types == nil || len(p.Errors) > 0 && (p.Types.Scope().Len() == 0 || p.IllTyped) {
			broken = append(broken, p.PkgPath)
			continue
		}
		m.packages[rel] = p.Types
	}
	if len(broken) > 0 {
		slices.Sort(broken)
		more := ""
		if len(broken) > 3 {
			broken, more = broken[:3], fmt.Sprintf(" and %d more", len(broken)-3)
		}
		m.notes = append(m.notes, fmt.Sprintf("Left out, because it doesn't compile here: %s%s", strings.Join(broken, ", "), more))
	}
	if len(m.packages) == 0 {
		return nil, fmt.Errorf("%s has no package that others can import", strings.TrimSuffix(pattern, "/..."))
	}
	return m, nil
}

// checkout writes a folder as it was at a commit.
func checkout(ctx context.Context, dir, commit, to string) error {
	data, err := output(ctx, dir, "git", "archive", "--format=tar", commit, ".")
	if err != nil {
		return err
	}
	r := tar.NewReader(bytes.NewReader(data))
	for {
		h, err := r.Next()
		if err == io.EOF {
			return nil
		} else if err != nil {
			return err
		}
		if !filepath.IsLocal(h.Name) {
			continue
		}
		name := filepath.Join(to, h.Name)
		switch h.Typeflag {
		case tar.TypeDir:
			err = os.MkdirAll(name, 0o777)
		case tar.TypeReg:
			var text []byte
			if text, err = io.ReadAll(r); err == nil {
				if err = os.MkdirAll(filepath.Dir(name), 0o777); err == nil {
					err = os.WriteFile(name, text, 0o666)
				}
			}
		}
		if err != nil {
			return err
		}
	}
}

// packageTask shows what a package offers, or a declaration of it with its comment. `go doc` does
// that, except for what a type gets from those it embeds.
func (s *server) packageTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	if len(args) == 0 || len(args) > 2 || strings.HasPrefix(args[0], "-") {
		return nil, errors.New("which package? `package-api net/http`, `package-api net/http.Client`, `package-api ./store.Cart.Add`")
	}
	what := []string{"doc"}
	if len(args) == 1 {
		if _, err := output(ctx, cwd, "go", "list", args[0]); err == nil {
			what = append(what, "-short")
		}
	}
	out, err := output(ctx, cwd, "go", append(what, args...)...)
	if err != nil {
		return nil, err
	}
	text := strings.TrimRight(string(out), "\n")
	if len(what) == 1 {
		if more := s.embeddedMethods(ctx, cwd, text, args[len(args)-1]); len(more) > 0 {
			text += "\n\nFrom what it embeds:\n" + strings.Join(more, "\n")
		}
	}
	return &taskAnswer{true, text, map[string]any{"text": text}}, nil
}

var importLine = regexp.MustCompile(`^package \S+ // import "([^"]+)"`)

// embeddedMethods returns the methods that a type has from others, given what `go doc` says about it.
func (s *server) embeddedMethods(ctx context.Context, cwd, doc, what string) (out []string) {
	m := importLine.FindStringSubmatch(doc)
	if m == nil {
		return nil
	}
	pkg := s.typesOf(ctx, cwd, m[1])
	if pkg == nil {
		return nil
	}
	name, ok := pkg.Scope().Lookup(what[strings.LastIndex(what, ".")+1:]).(*types.TypeName)
	if !ok {
		return nil
	}
	qual := types.RelativeTo(pkg)
	add := func(f *types.Func) {
		if f.Exported() {
			from := ""
			if r := f.Signature().Recv(); r != nil {
				from = "  from " + strings.TrimLeft(types.TypeString(r.Type(), qual), "*")
			}
			out = append(out, "    "+f.Name()+strings.TrimPrefix(types.TypeString(f.Signature(), qual), "func")+from)
		}
	}
	if i, ok := name.Type().Underlying().(*types.Interface); ok {
		own := make(map[string]bool)
		for f := range i.ExplicitMethods() {
			own[f.Name()] = true
		}
		for f := range i.Methods() {
			if !own[f.Name()] {
				add(f)
			}
		}
		return out
	}
	for sel := range types.NewMethodSet(types.NewPointer(name.Type())).Methods() {
		if len(sel.Index()) > 1 {
			add(sel.Obj().(*types.Func))
		}
	}
	return out
}

// typesOf returns a package that the project uses, or that it could.
func (s *server) typesOf(ctx context.Context, cwd, path string) *types.Package {
	for _, v := range s.usualViews() {
		snapshot, release, err := v.Snapshot()
		if err != nil {
			continue
		}
		defer release()
		for _, mp := range snapshot.MetadataGraph().ForPackagePath[metadata.PackagePath(path)] {
			if mp.ForTest == "" {
				if pkgs, err := snapshot.TypeCheck(ctx, mp.ID); err == nil {
					return pkgs[0].Types()
				}
			}
		}
	}
	list, err := packages.Load(&packages.Config{
		Context: ctx,
		Dir:     cwd,
		Env:     append(os.Environ(), "PWD="+cwd),
		Mode:    packages.NeedName | packages.NeedTypes | packages.NeedImports | packages.NeedDeps | packages.NeedExportFile,
	}, path)
	if err != nil || len(list) != 1 {
		return nil
	}
	return list[0].Types
}
