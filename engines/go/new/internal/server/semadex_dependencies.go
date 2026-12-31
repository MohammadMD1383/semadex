// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"maps"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A dependency is how often one package, folder or file uses another, and where first.
type dependency struct {
	From      string `json:"from,omitempty"`
	To        string `json:"to"`
	Uses      int    `json:"uses"`
	File      string `json:"file"`
	Line      int    `json:"line"`
	OnlyTests bool   `json:"only_tests"`
}

type pair struct{ from, to string }

type dependencies map[pair]*dependency

func (d dependencies) note(from, to string, u golang.SemadexUse) {
	test := strings.HasSuffix(u.FromFile, "_test.go")
	k := pair{from, to}
	old := d[k]
	if old == nil {
		d[k] = &dependency{from, to, u.Times, u.FromFile, u.Line, test}
		return
	}
	// A place in the program says more than one in a test.
	if old.OnlyTests && !test || old.OnlyTests == test && (u.FromFile < old.File || u.FromFile == old.File && u.Line < old.Line) {
		old.File, old.Line = u.FromFile, u.Line
	}
	old.Uses += u.Times
	old.OnlyTests = old.OnlyTests && test
}

func (d dependencies) sorted(root string, order func(a, b *dependency) int) []*dependency {
	out := []*dependency{}
	for _, u := range d {
		c := *u
		c.File = relative(root, c.File)
		out = append(out, &c)
	}
	slices.SortFunc(out, func(a, b *dependency) int {
		return cmp.Or(order(a, b), cmp.Compare(a.From, b.From), cmp.Compare(a.To, b.To))
	})
	return out
}

func (d *dependency) String() string {
	tests := ""
	if d.OnlyTests {
		tests = ", only tests"
	}
	return fmt.Sprintf("%s%s, first at %s:%d", plural(d.Uses, "use", "uses"), tests, d.File, d.Line)
}

type circle struct {
	In      string   `json:"in"`
	Members []string `json:"members"`
	Places  []string `json:"places"`
}

// fork returns the paths up to where the two part, and what is above, for a/b/c and a/d: a, a/b and
// a/d. It returns false if one is in the other.
func fork(from, to string) (above, a, b string, ok bool) {
	x, y := strings.Split(from, "/"), strings.Split(to, "/")
	for i := range min(len(x), len(y)) {
		if x[i] != y[i] {
			return strings.Join(x[:i], "/"), strings.Join(x[:i+1], "/"), strings.Join(y[:i+1], "/"), true
		}
	}
	return "", "", "", false
}

// circles returns the shortest ways from something back to itself, until each member of a group that
// needs each other is on one.
func circles(uses dependencies) (out [][]string) {
	next := make(map[string][]string)
	for _, k := range slices.SortedFunc(maps.Keys(uses), func(a, b pair) int { return cmp.Or(cmp.Compare(a.from, b.from), cmp.Compare(a.to, b.to)) }) {
		next[k.from] = append(next[k.from], k.to)
	}
	back := func(start string) []string {
		before := make(map[string]string)
		todo := []string{start}
		for len(todo) > 0 {
			x := todo[0]
			todo = todo[1:]
			for _, y := range next[x] {
				if y == start {
					way := []string{x}
					for way[len(way)-1] != start {
						way = append(way, before[way[len(way)-1]])
					}
					slices.Reverse(way)
					return way
				}
				if _, ok := before[y]; !ok {
					before[y] = x
					todo = append(todo, y)
				}
			}
		}
		return nil
	}
	covered := make(map[string]bool)
	for _, start := range slices.Sorted(maps.Keys(next)) {
		if covered[start] {
			continue
		}
		if way := back(start); way != nil {
			for _, m := range way {
				covered[m] = true
			}
			out = append(out, way)
		}
	}
	slices.SortStableFunc(out, func(a, b []string) int { return len(a) - len(b) })
	return out
}

func (s *server) dependenciesTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	const usage = "[PACKAGE|PATH..] [--depth N] [--cycles]"
	depth, cycles := 0, false
	var asked []string
	for i := 0; i < len(args); i++ {
		a := args[i]
		n, isDepth := strings.CutPrefix(a, "--depth=")
		if a == "--depth" && i+1 < len(args) {
			i++
			n, isDepth = args[i], true
		}
		switch {
		case isDepth:
			var err error
			if depth, err = strconv.Atoi(n); err != nil || depth < 1 {
				return nil, fmt.Errorf("--depth needs a number from 1, not %q", n)
			}
		case a == "--cycles":
			cycles = true
		case strings.HasPrefix(a, "-"):
			return nil, fmt.Errorf("unknown option %s; use %s", a, usage)
		default:
			asked = append(asked, a)
		}
	}
	if len(asked) > 0 && depth > 0 {
		return nil, errors.New("--depth is for the overview, without a package or path")
	}
	views := s.usualViews()
	if len(views) == 0 {
		return nil, errors.New("no Go project is open")
	}
	root := views[0].Root().Path()

	var uses []golang.SemadexUse
	dirs := make(map[string]string) // package -> folder
	var modules [][]byte
	where, err := s.everywhere(ctx, func(uri protocol.DocumentURI, content []byte) bool {
		return slices.ContainsFunc(modules, func(m []byte) bool { return bytes.Contains(content, m) })
	}, func(snapshot *cache.Snapshot, only func(protocol.DocumentURI) bool) error {
		all, err := snapshot.WorkspaceMetadata(ctx)
		if err != nil {
			return err
		}
		for _, mp := range all {
			if len(mp.GoFiles) == 0 || mp.ForTest != "" || metadata.IsCommandLineArguments(mp.ID) {
				continue
			}
			dirs[string(mp.PkgPath)] = mp.GoFiles[0].DirPath()
			if mp.Module != nil {
				if m := []byte(`"` + mp.Module.Path); !slices.ContainsFunc(modules, func(o []byte) bool { return bytes.Equal(o, m) }) {
					modules = append(modules, m)
				}
			}
		}
		found, err := golang.SemadexDependencies(ctx, snapshot, only)
		uses = append(uses, found...)
		return err
	})
	if err != nil {
		return nil, err
	}
	where.release()

	// A package is called by its folder, as in commands for go.
	name := func(pkg string) string {
		if dir, ok := dirs[pkg]; ok {
			return relative(root, dir)
		}
		return pkg
	}
	var below []string // files and folders
	for _, a := range asked {
		if dir, ok := dirs[a]; ok {
			below = append(below, dir)
			continue
		}
		path := a
		if !filepath.IsAbs(path) {
			path = filepath.Join(cwd, path)
		}
		path = strings.TrimSuffix(filepath.Clean(path), string(filepath.Separator)+"...")
		if !slices.ContainsFunc(uses, func(u golang.SemadexUse) bool { return within(u.FromFile, path) || within(u.ToFile, path) }) &&
			!slices.ContainsFunc(slices.Collect(maps.Values(dirs)), func(d string) bool { return within(d, path) }) {
			var similar []string
			for p, dir := range dirs {
				if strings.HasSuffix(p, "/"+a) {
					similar = append(similar, relative(root, dir))
				}
			}
			slices.Sort(similar)
			if len(similar) == 1 {
				below = append(below, filepath.Join(root, similar[0]))
				continue
			} else if len(similar) > 1 {
				return nil, fmt.Errorf("%s can be %s", a, strings.Join(similar, ", "))
			}
			return nil, fmt.Errorf("%s is no package or file of this project", a)
		}
		below = append(below, path)
	}
	isAsked := func(path string) bool {
		return path != "" && slices.ContainsFunc(below, func(b string) bool { return within(path, b) })
	}
	fold := func(p string) string {
		if parts := strings.Split(p, "/"); depth > 0 && len(parts) > depth {
			return strings.Join(parts[:depth], "/")
		}
		return p
	}

	packages, out, back, outside := make(dependencies), make(dependencies), make(dependencies), make(dependencies)
	levels := make(map[string]dependencies)
	for _, u := range uses {
		from, to := name(u.From), name(u.To)
		if _, ok := dirs[u.To]; !ok {
			if isAsked(u.FromFile) {
				outside.note("", to, u)
			}
			continue
		}
		if a, b := fold(from), fold(to); a != b {
			packages.note(a, b, u)
		}
		toFile := cmp.Or(u.ToFile, filepath.Join(dirs[u.To], "x")) // only loaded
		switch a, b := isAsked(u.FromFile), isAsked(toFile); {
		case a && !b:
			out.note("", to, u)
		case b && !a:
			back.note("", from, u)
		}
		if above, a, b, ok := fork(from, to); ok && !strings.HasSuffix(u.FromFile, "_test.go") {
			if levels[above] == nil {
				levels[above] = make(dependencies)
			}
			levels[above].note(a, b, u)
		}
	}

	var text strings.Builder
	data := make(map[string]any)
	often := func(a, b *dependency) int { return b.Uses - a.Uses }
	list := func(title string, d dependencies, nothing string) {
		fmt.Fprintf(&text, "%s\n", title)
		all := d.sorted(root, often)
		for i, u := range all {
			if i == mostShown {
				fmt.Fprintf(&text, "  … and %d more, which JSON output lists\n", len(all)-i)
				break
			}
			fmt.Fprintf(&text, "  %s  %s\n", u.To, u)
		}
		if len(all) == 0 {
			fmt.Fprintf(&text, "  %s\n", nothing)
		}
		text.WriteString("\n")
	}
	if len(asked) > 0 {
		data["uses"], data["used_by"], data["outside"] = out.sorted(root, often), back.sorted(root, often), outside.sorted(root, often)
		if !cycles {
			list("It uses:", out, "nothing else in the project")
			list("It is used by:", back, "nothing else in the project")
			list("It uses from outside of the project:", outside, "nothing")
		}
	} else {
		all := packages.sorted(root, func(a, b *dependency) int { return 0 })
		data["packages"] = all
		if !cycles && len(all) > 0 {
			shown := all
			text.WriteString("Packages:\n")
			if len(all) > mostShown {
				shown = packages.sorted(root, often)[:mostShown]
			}
			for _, u := range shown {
				fmt.Fprintf(&text, "  %s -> %s  %s\n", u.From, u.To, u)
			}
			if n := len(all) - len(shown); n > 0 {
				fmt.Fprintf(&text, "  … and %d with fewer uses; name a package or folder, use --depth 1 for folders, or take JSON\n", n)
			}
			text.WriteString("\n")
		}
	}

	tangled := []circle{}
	for _, above := range slices.Sorted(maps.Keys(levels)) {
		level := levels[above]
		var ways [][]string
		for _, way := range circles(level) {
			// Of those only the ones that go through what was asked.
			if len(asked) == 0 || slices.ContainsFunc(way, func(m string) bool {
				path := filepath.Join(root, m)
				return isAsked(path) || slices.ContainsFunc(below, func(b string) bool { return within(b, path) })
			}) {
				ways = append(ways, way)
			}
		}
		if len(ways) == 0 {
			continue
		}
		title := "Folders that need each other:"
		if above != "" {
			title = "Folders in " + above + " that need each other:"
		}
		fmt.Fprintln(&text, title)
		for n, way := range ways {
			c := circle{In: above, Members: way}
			var names []string
			for i, m := range way {
				u := level[pair{m, way[(i+1)%len(way)]}]
				c.Places = append(c.Places, fmt.Sprintf("%s:%d", relative(root, u.File), u.Line))
				names = append(names, m[strings.LastIndexByte(m, '/')+1:])
			}
			if n < mostShown {
				fmt.Fprintf(&text, "  %s -> %s  %s\n", strings.Join(names, " -> "), names[0], strings.Join(c.Places, ", "))
			} else if n == mostShown {
				fmt.Fprintf(&text, "  … and %d more\n", len(ways)-n)
			}
			tangled = append(tangled, c)
		}
		text.WriteString("\n")
	}
	data["circles"] = tangled
	if len(tangled) == 0 {
		if len(asked) > 0 {
			text.WriteString("Nothing here is part of a circle.\n")
		} else {
			text.WriteString("No folders need each other. Go allows no circles between packages.\n")
		}
	}
	if len(where.skipped) > 0 {
		fmt.Fprintf(&text, "Not seen: files only for %s\n", strings.Join(where.skipped, ", "))
	}
	return &taskAnswer{true, strings.TrimRight(text.String(), "\n") + "\n", data}, nil
}

// within reports whether a path is another or below it.
func within(path, dir string) bool {
	return path == dir || strings.HasPrefix(path, dir+string(filepath.Separator))
}
