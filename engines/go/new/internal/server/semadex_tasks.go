// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/util/pathutil"
	"golang.org/x/tools/internal/jsonrpc2"
	"golang.org/x/tools/internal/moremaps"
)

type taskAnswer struct {
	OK   bool   `json:"ok"`
	Text string `json:"text"`
	Data any    `json:"data"`
}

// SemadexTasks answers `semadex/task`: questions about the whole project.
func SemadexTasks(svr protocol.Server, next jsonrpc2.Handler) jsonrpc2.Handler {
	return func(ctx context.Context, reply jsonrpc2.Replier, req jsonrpc2.Request) error {
		s, ok := svr.(*server)
		if req.Method() != "semadex/task" || !ok {
			return next(ctx, reply, req)
		}
		var p struct {
			Task string   `json:"task"`
			Args []string `json:"args"`
			Cwd  string   `json:"cwd"`
		}
		if err := json.Unmarshal(req.Params(), &p); err != nil {
			return reply(ctx, nil, fmt.Errorf("%w: %w", jsonrpc2.ErrParse, err))
		}
		tasks := map[string]func(context.Context, string, []string) (*taskAnswer, error){
			"unused":         s.unusedTask,
			"affected-tests": s.affectedTask,
			"dependencies":   s.dependenciesTask,
			"tests":          s.testsTask,
			"coverage":       s.coverageTask,
			"api-diff":       s.apiTask,
			"package-api":    s.packageTask,
			"profile":        s.profileTask,
			"find":           s.findTask,
			"replace":        s.replaceTask,
		}
		task := tasks[p.Task]
		if task == nil {
			return reply(ctx, nil, fmt.Errorf("unknown task %q", p.Task))
		}
		if views := s.session.Views(); slices.Contains([]string{"tests", "coverage", "api-diff", "package-api", "profile"}, p.Task) && len(views) > 0 &&
			!slices.ContainsFunc(views, func(v *cache.View) bool { return v.Type() != cache.GoPackagesDriverView }) {
			return reply(ctx, nil, refusal(s, errors.New("this needs the go command, and only Bazel knows this project; `run test -- //lib/...` runs its tests")))
		}
		answer, err := task(ctx, p.Cwd, p.Args)
		if err != nil && ctx.Err() == nil {
			err = refusal(s, err)
		}
		return reply(ctx, answer, err)
	}
}

// graph returns the graph of all modules of the project, and the folder of the project.
func (s *server) graph(ctx context.Context) (root string, _ *golang.SemadexGraph, _ error) {
	views := s.usualViews()
	if len(views) == 0 {
		return "", nil, errors.New("no Go project is open")
	}
	root = views[0].Folder().Dir.Path()
	roots := []string{root}
	for _, v := range views {
		if r := v.Root().Path(); !pathutil.InDir(root, r) {
			roots = append(roots, r)
		}
	}
	g, err := golang.SemadexUses(ctx, roots, func(add func(*cache.Snapshot) error) error {
		for _, v := range views {
			snapshot, release, err := v.Snapshot()
			if err != nil {
				return err
			}
			err = add(snapshot)
			release()
			if err != nil {
				return err
			}
			modules, err := s.session.SemadexOtherModules(ctx, v, views)
			if err != nil {
				return err
			}
			for _, m := range modules {
				if err := s.session.SemadexIn(ctx, m, add); err != nil {
					return err
				}
			}
		}
		return nil
	})
	return root, g, err
}

func relative(root, path string) string {
	if rel, err := filepath.Rel(root, path); err == nil {
		return filepath.ToSlash(rel)
	}
	return path
}

func byPlace(a, b *golang.SemadexDecl) int {
	return cmp.Or(cmp.Compare(filepath.Dir(a.Path), filepath.Dir(b.Path)), cmp.Compare(a.Path, b.Path), cmp.Compare(a.Start, b.Start))
}

const (
	mostShown = 100
	mostNamed = 15 // tests in one command; more are run with their whole package
)

type unusedItem struct {
	Path string `json:"path"`
	Line int    `json:"line"`
	Kind string `json:"kind"`
	Name string `json:"name"`
}

func (s *server) unusedTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	public := true
	var below []string
	for _, a := range args {
		switch {
		case a == "--public":
			public = false
		case strings.HasPrefix(a, "-"):
			return nil, fmt.Errorf("unknown option %s; use [PATH..] [--public]", a)
		case filepath.IsAbs(a):
			below = append(below, filepath.Clean(a))
		default:
			below = append(below, filepath.Join(cwd, a))
		}
	}
	data := map[string][]unusedItem{"unused": {}, "tests_only": {}}
	kept := 0
	root, g, err := s.graph(ctx)
	if err != nil {
		return nil, err
	}
	items := func(key string, ds []*golang.SemadexDecl) {
		slices.SortFunc(ds, byPlace)
		for _, d := range ds {
			if len(below) > 0 && !slices.ContainsFunc(below, func(b string) bool { return d.Path == b || strings.HasPrefix(d.Path, b+string(filepath.Separator)) }) {
				continue
			}
			name := d.Name
			if d.Owner >= 0 {
				name = g.Decls[d.Owner].Name + "." + name
			}
			data[key] = append(data[key], unusedItem{relative(root, d.Path), d.Line, d.Kind, name})
		}
	}
	nothing, tests := g.Unused(public)
	items("unused", nothing)
	items("tests_only", tests)
	if public {
		more, others := g.Unused(false)
		kept += len(more) + len(others) - len(nothing) - len(tests)
	}
	var text strings.Builder
	for _, group := range []struct{ title, key string }{{"Nothing uses", "unused"}, {"Only tests use", "tests_only"}} {
		list := data[group.key]
		if len(list) == 0 {
			continue
		}
		fmt.Fprintf(&text, "%s (%d):\n", group.title, len(list))
		for i, d := range list {
			if i == mostShown {
				fmt.Fprintf(&text, "  and %d more, which JSON output lists\n", len(list)-mostShown)
				break
			}
			fmt.Fprintf(&text, "  %s:%d %s %s\n", d.Path, d.Line, d.Kind, d.Name)
		}
	}
	if text.Len() == 0 {
		text.WriteString("Everything is used.\n")
	}
	if kept > 0 {
		fmt.Fprintf(&text, "%s unused here, but other modules can use them; --public lists them.\n", plural(kept, "exported name is", "exported names are"))
	}
	text.WriteString("Not seen: names found at run time through reflection, and what is declared only for other systems or build tags.\n")
	return &taskAnswer{true, text.String(), data}, nil
}

func plural(n int, one, many string) string {
	if n == 1 {
		return "1 " + one
	}
	return fmt.Sprintf("%d %s", n, many)
}

type affectedItem struct {
	Package string   `json:"package"`
	Tests   []string `json:"tests"`
	All     bool     `json:"all"`
	Command string   `json:"command"`
	dir     string
	goTest  string // the command, with the folder of its module
}

// inWork reports whether a go.work file makes a folder part of the project.
func (s *server) inWork(dir string) bool {
	return slices.ContainsFunc(s.usualViews(), func(v *cache.View) bool {
		return v.Type() == cache.GoWorkView && slices.ContainsFunc(v.ModFiles(), func(mod protocol.DocumentURI) bool { return mod.DirPath() == moduleOf(dir) })
	})
}

// placeOf splits FILE:LINE. The line is 0 if there is none.
func placeOf(cwd, arg string) (path string, line int) {
	path = arg
	if i := strings.LastIndexByte(arg, ':'); i > 0 {
		if n, err := strconv.Atoi(arg[i+1:]); err == nil && n > 0 {
			path, line = arg[:i], n
		}
	}
	if !filepath.IsAbs(path) {
		path = filepath.Join(cwd, path)
	}
	return filepath.Clean(path), line
}

func (s *server) affectedTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	since := "HEAD"
	changes := make(map[string][]protocol.Range)
	for i := 0; i < len(args); i++ {
		a := args[i]
		switch v, ok := strings.CutPrefix(a, "--since="); {
		case ok:
			since = v
		case a == "--since" && i+1 < len(args):
			i++
			since = args[i]
		case strings.HasPrefix(a, "-"):
			return nil, fmt.Errorf("unknown option %s; use [FILE[:LINE]..] [--since COMMIT]", a)
		default:
			path, line := placeOf(cwd, a)
			info, err := os.Stat(path)
			if err != nil {
				return nil, fmt.Errorf("there is no %s", a)
			}
			if old, ok := changes[path]; line > 0 && (!ok || old != nil) {
				at := uint32(line - 1)
				changes[path] = append(old, protocol.Range{Start: protocol.Position{Line: at}, End: protocol.Position{Line: at + 1}})
			} else {
				changes[path] = nil
			}
			if info.IsDir() {
				delete(changes, path)
				files, err := filepath.Glob(filepath.Join(path, "*.go"))
				if err != nil || len(files) == 0 {
					return nil, fmt.Errorf("%s has no Go files", a)
				}
				for _, f := range files {
					changes[f] = nil
				}
			}
		}
	}
	what := plural(len(changes), "file", "files")
	if len(changes) == 0 {
		if strings.HasPrefix(since, "-") {
			return nil, fmt.Errorf("%s is no commit", since)
		}
		var err error
		if changes, err = changedLines(ctx, cwd, since); err != nil {
			return nil, err
		}
		if len(changes) == 0 {
			return nil, fmt.Errorf("git shows no change since %s; name files, or a commit with --since", since)
		}
		what = fmt.Sprintf("the changes since %s in %s", since, plural(len(changes), "file", "files"))
	}
	var settings []string
	for path := range changes {
		if slices.Contains([]string{"go.mod", "go.sum", "go.work", "go.work.sum", "modules.txt"}, filepath.Base(path)) {
			settings = append(settings, filepath.Base(path))
			delete(changes, path)
		}
	}
	slices.Sort(settings)
	var items []affectedItem
	var unknown []string
	total, affected := 0, 0
	root, g, err := s.graph(ctx)
	if err != nil {
		return nil, err
	}
	all := make(map[string]int)
	for _, d := range g.Decls {
		if d.IsTest() {
			all[filepath.Dir(d.Path)]++
			total++
		}
	}
	tests, not := g.Affected(changes, len(settings) > 0)
	for _, path := range not {
		unknown = append(unknown, relative(root, path))
	}
	slices.SortFunc(tests, byPlace)
	affected += len(tests)
	for len(tests) > 0 {
		dir := filepath.Dir(tests[0].Path)
		n := slices.IndexFunc(tests, func(d *golang.SemadexDecl) bool { return filepath.Dir(d.Path) != dir })
		if n < 0 {
			n = len(tests)
		}
		at := root
		if !s.inWork(dir) {
			at = moduleOf(dir)
		}
		item := affectedItem{Package: "./" + relative(at, dir), All: n == all[dir], dir: dir, goTest: "go test"}
		if item.Package == "./." {
			item.Package = "."
		}
		if at != root {
			item.goTest += " -C " + relative(root, at)
		}
		for _, d := range tests[:n] {
			item.Tests = append(item.Tests, d.Name)
		}
		item.Command = item.goTest + " " + item.Package
		if !item.All {
			item.Command += " -run '^(" + strings.Join(item.Tests, "|") + ")$'"
		}
		items = append(items, item)
		tests = tests[n:]
	}
	var text strings.Builder
	fmt.Fprintf(&text, "%s of %d can notice %s", plural(affected, "test", "tests"), total, what)
	if len(items) == 0 {
		text.WriteString(".\n")
	} else {
		text.WriteString(":\n")
	}
	whole := make(map[string][]string)
	for _, i := range items {
		if i.All {
			whole[i.goTest] = append(whole[i.goTest], i.Package)
		} else if len(i.Tests) > mostNamed {
			fmt.Fprintf(&text, "  %s %s  (for %d of its tests)\n", i.goTest, i.Package, len(i.Tests))
		} else {
			fmt.Fprintf(&text, "  %s\n", i.Command)
		}
	}
	for goTest, packages := range moremaps.Sorted(whole) {
		fmt.Fprintf(&text, "  %s %s\n", goTest, strings.Join(packages, " "))
	}
	if len(settings) > 0 {
		fmt.Fprintf(&text, "Dependencies can change every test: %s\n", strings.Join(settings, ", "))
	}
	if len(unknown) > 0 {
		fmt.Fprintf(&text, "No test is known to read: %s\n", strings.Join(unknown, ", "))
	}
	return &taskAnswer{true, text.String(), map[string]any{"packages": items, "tests": affected, "of": total, "settings": settings, "unknown": unknown}}, nil
}

var hunk = regexp.MustCompile(`^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@`)

// changedLines asks git what changed since a commit, files that it doesn't know yet included.
func changedLines(ctx context.Context, dir, since string) (map[string][]protocol.Range, error) {
	git := func(args ...string) ([]byte, error) {
		cmd := exec.CommandContext(ctx, "git", append([]string{"-c", "core.quotePath=false"}, args...)...)
		cmd.Dir = dir
		out, err := cmd.Output()
		if e, ok := err.(*exec.ExitError); ok {
			return nil, errors.New(strings.TrimSpace(string(e.Stderr)))
		}
		return out, err
	}
	top, err := git("rev-parse", "--show-toplevel")
	if err != nil {
		return nil, err
	}
	root := spelledLike(strings.TrimSpace(string(top)), dir)
	diff, err := git("diff", "--unified=0", "--no-ext-diff", "--no-color", "--no-renames", "--src-prefix=a/", "--dst-prefix=b/", since, "--")
	if err != nil {
		return nil, err
	}
	changes := make(map[string][]protocol.Range)
	var path string
	var removed bool // code in this hunk
	var at uint32
	inHunk, waits := false, false
	flush := func() {
		if waits && removed {
			changes[path] = append(changes[path], protocol.Range{Start: protocol.Position{Line: at}, End: protocol.Position{Line: at}})
		}
		waits, removed = false, false
	}
	for line := range bytes.Lines(diff) {
		l := strings.TrimRight(string(line), "\r\n")
		switch {
		case strings.HasPrefix(l, "diff --git "):
			flush()
			inHunk = false
		case !inHunk && strings.HasPrefix(l, "--- a/"):
			path = filepath.Join(root, strings.TrimSuffix(l[len("--- a/"):], "\t"))
			changes[path] = []protocol.Range{}
		case !inHunk && strings.HasPrefix(l, "+++ b/"):
			path = filepath.Join(root, strings.TrimSuffix(l[len("+++ b/"):], "\t"))
			if changes[path] == nil {
				changes[path] = []protocol.Range{}
			}
		case !inHunk && strings.HasPrefix(l, "Binary files ") && strings.HasSuffix(l, " differ"):
			if _, name, ok := strings.Cut(strings.TrimSuffix(l, " differ"), " and b/"); ok {
				changes[filepath.Join(root, name)] = nil
			}
		case strings.HasPrefix(l, "@@ "):
			flush()
			inHunk = true
			m := hunk.FindStringSubmatch(l)
			if m == nil {
				continue
			}
			from, _ := strconv.Atoi(m[1])
			n := 1
			if m[2] != "" {
				n, _ = strconv.Atoi(m[2])
			}
			if n == 0 { // after this line
				at, waits = uint32(from), true
				continue
			}
			changes[path] = append(changes[path], protocol.Range{Start: protocol.Position{Line: uint32(from - 1)}, End: protocol.Position{Line: uint32(from - 1 + n)}})
		case inHunk && strings.HasPrefix(l, "-"):
			code := strings.TrimSpace(l[1:])
			removed = removed || code != "" && !strings.HasPrefix(code, "//")
		}
	}
	flush()
	fresh, err := git("ls-files", "--others", "--exclude-standard", "--full-name", "-z", root)
	if err != nil {
		return nil, err
	}
	for name := range strings.SplitSeq(string(fresh), "\x00") {
		if name != "" {
			changes[filepath.Join(root, name)] = nil
		}
	}
	return changes, nil
}

// spelledLike returns the name of a directory in the spelling of another one below it. Git resolves links,
// such as /var on macOS, which everything else here leaves as they are.
func spelledLike(top, below string) string {
	want, err := os.Stat(top)
	if err != nil {
		return top
	}
	for d := filepath.Clean(below); ; d = filepath.Dir(d) {
		if got, err := os.Stat(d); err == nil && os.SameFile(got, want) {
			return d
		}
		if d == filepath.Dir(d) {
			return top
		}
	}
}
