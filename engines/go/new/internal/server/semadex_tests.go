// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bufio"
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
)

const testsUsage = "use [FILE[:LINE]|FOLDER|NAME..] [--affected] [--since COMMIT] [--times N] [-- GO-TEST-ARGS]"

// A testRun is one call of go test.
type testRun struct {
	dir   string // where it runs, always inside the module of the tests
	where []string
	run   []string // regular expressions for -run, all if there are none
	suite []string // methods of testify suites
}

type failedTestRun struct {
	Package string `json:"package"`
	Test    string `json:"test,omitempty"`
	Path    string `json:"path,omitempty"`
	Line    int    `json:"line,omitempty"`
	Output  string `json:"output"`
	Failed  int    `json:"failed"`
	Runs    int    `json:"runs"`
}

type testEvent struct {
	Action     string
	Package    string
	ImportPath string
	Test       string
	Output     string
	Elapsed    float64
}

type testKey struct{ pkg, test string }

// testsTask runs tests and tells only what failed.
func (s *server) testsTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	var asked, more, since []string
	affected := false
	times := 1
	for i := 0; i < len(args); i++ {
		a := args[i]
		value := func(name string) (string, bool) {
			if v, ok := strings.CutPrefix(a, name+"="); ok {
				return v, true
			}
			if a == name && i+1 < len(args) {
				i++
				return args[i], true
			}
			return "", false
		}
		if a == "--" {
			more = args[i+1:]
			break
		} else if a == "--affected" {
			affected = true
		} else if v, ok := value("--since"); ok {
			affected = true
			since = []string{"--since", v}
		} else if v, ok := value("--times"); ok {
			n, err := strconv.Atoi(v)
			if err != nil || n < 1 {
				return nil, fmt.Errorf("--times takes a number, not %s", v)
			}
			times = n
		} else if strings.HasPrefix(a, "-") {
			return nil, fmt.Errorf("unknown option %s; %s", a, testsUsage)
		} else {
			asked = append(asked, a)
		}
	}
	var runs []*testRun
	var note string
	if affected {
		if len(since) > 0 && len(asked) > 0 {
			return nil, errors.New("name files or a commit, not both")
		}
		answer, err := s.affectedTask(ctx, cwd, append(asked, since...))
		if err != nil {
			return nil, err
		}
		data := answer.Data.(map[string]any)
		note = fmt.Sprintf("These are the %d of %d tests that can notice the change.\n", data["tests"], data["of"])
		if settings := data["settings"].([]string); len(settings) > 0 {
			note += "Dependencies changed as well, which can change every test: " + strings.Join(settings, ", ") + "\n"
		}
		for _, item := range data["packages"].([]affectedItem) {
			t := &testRun{dir: item.dir, where: []string{"."}}
			if !item.All {
				t.run = []string{"^(" + strings.Join(item.Tests, "|") + ")$"}
			}
			runs = append(runs, t)
		}
		if len(runs) == 0 {
			return &taskAnswer{true, "No test can notice the change, as far as the code shows.\n", map[string]any{"passed": 0, "failed": []failedTestRun{}, "skipped": 0}}, nil
		}
	} else {
		var err error
		if runs, err = s.testsAt(cwd, asked); err != nil {
			return nil, err
		}
	}
	return runTests(ctx, cwd, merged(runs), times, more, note)
}

// testsAt finds what was asked for: files, folders, a line of a file, and names.
func (s *server) testsAt(cwd string, asked []string) ([]*testRun, error) {
	var runs []*testRun
	var names []string
	for _, a := range asked {
		path, line := placeOf(cwd, a)
		path = strings.TrimSuffix(path, string(filepath.Separator)+"...")
		info, err := os.Stat(path)
		if err != nil {
			if strings.ContainsAny(a, `/\`) && !strings.HasPrefix(a, "Test") || strings.HasSuffix(path, ".go") {
				return nil, fmt.Errorf("there is no %s", a)
			}
			names = append(names, a)
			continue
		}
		if info.IsDir() {
			runs = append(runs, &testRun{dir: path, where: []string{"./..."}})
			continue
		}
		if !strings.HasSuffix(path, "_test.go") {
			if line > 0 || !strings.HasSuffix(path, ".go") {
				return nil, fmt.Errorf("%s is no file of tests; `tests %s --affected` runs the tests that get there", a, a)
			}
			runs = append(runs, &testRun{dir: filepath.Dir(path), where: []string{"."}})
			continue
		}
		t, err := testsIn(path, line)
		if err != nil {
			return nil, err
		}
		runs = append(runs, t)
	}
	if len(names) > 0 || len(runs) == 0 {
		var run []string
		for _, n := range names {
			parts := strings.Split(n, "/")
			for i, p := range parts {
				// go test shows spaces in names as underscores.
				parts[i] = "^" + regexp.QuoteMeta(strings.ReplaceAll(p, " ", "_")) + "$"
			}
			run = append(run, strings.Join(parts, "/"))
		}
		for _, v := range s.usualViews() {
			root := v.Root().Path()
			pattern := "./..."
			if _, err := os.Stat(filepath.Join(root, "go.work")); err == nil {
				pattern = "work"
			}
			if len(run) == 0 {
				runs = append(runs, &testRun{dir: root, where: []string{pattern}})
			}
			for _, r := range run {
				runs = append(runs, &testRun{dir: root, where: []string{pattern}, run: []string{r}})
			}
		}
	}
	return runs, nil
}

var isTestName = regexp.MustCompile(`^(Test|Example|Fuzz)([^\p{Ll}].*)?$`)

// testsIn returns the tests of a file, or the one at a line, down to the subtest if its name is
// written out.
func testsIn(path string, line int) (*testRun, error) {
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, path, nil, parser.SkipObjectResolution)
	if f == nil {
		return nil, err
	}
	t := &testRun{dir: filepath.Dir(path), where: []string{"."}}
	at := func(n ast.Node) bool {
		return line == 0 || fset.Position(n.Pos()).Line <= line && line <= fset.Position(n.End()).Line
	}
	var names []string
	for _, d := range f.Decls {
		fn, ok := d.(*ast.FuncDecl)
		if !ok || !at(fn) || !isTestName.MatchString(fn.Name.Name) {
			continue
		}
		if fn.Recv != nil {
			t.suite = append(t.suite, fn.Name.Name)
			continue
		}
		name := "^" + fn.Name.Name + "$"
		if line > 0 && fn.Body != nil {
			ast.Inspect(fn.Body, func(n ast.Node) bool {
				call, ok := n.(*ast.CallExpr)
				if !ok || len(call.Args) != 2 || !at(call) {
					return true
				}
				if sel, ok := call.Fun.(*ast.SelectorExpr); ok && sel.Sel.Name == "Run" {
					if lit, ok := call.Args[0].(*ast.BasicLit); ok && lit.Kind == token.STRING {
						if sub, err := strconv.Unquote(lit.Value); err == nil {
							name += "/^" + regexp.QuoteMeta(strings.ReplaceAll(sub, " ", "_")) + "$"
						}
					}
				}
				return true
			})
			t.run = append(t.run, name)
			return t, nil
		}
		names = append(names, fn.Name.Name)
	}
	if len(names) > 0 {
		t.run = []string{"^(" + strings.Join(names, "|") + ")$"}
		t.suite = nil // the functions start the suites
	}
	if len(t.run)+len(t.suite) == 0 {
		if line > 0 {
			return nil, fmt.Errorf("no test at line %d of %s", line, filepath.Base(path))
		}
		return nil, fmt.Errorf("no test in %s", filepath.Base(path))
	}
	return t, nil
}

// moduleOf returns the folder of the module that a folder is in.
func moduleOf(dir string) string {
	for d := dir; ; d = filepath.Dir(d) {
		if exists(filepath.Join(d, "go.mod")) {
			return d
		}
		if d == filepath.Dir(d) {
			return dir
		}
	}
}

// merged puts runs together that go test can do at once, so that packages run side by side.
func merged(runs []*testRun) []*testRun {
	var out []*testRun
	for _, r := range runs {
		if len(r.where) == 1 && r.where[0] != "work" {
			if root := moduleOf(r.dir); root != r.dir {
				rel, err := filepath.Rel(root, r.dir)
				if err == nil {
					where := "./" + filepath.ToSlash(rel)
					if r.where[0] == "./..." {
						where += "/..."
					}
					r = &testRun{dir: root, where: []string{where}, run: r.run, suite: r.suite}
				}
			}
		}
		simple := func(r *testRun) bool {
			return len(r.suite) == 0 && !slices.ContainsFunc(r.run, func(p string) bool { return strings.Contains(p, "/") })
		}
		i := slices.IndexFunc(out, func(o *testRun) bool {
			if o.dir != r.dir || !simple(o) || !simple(r) {
				return false
			}
			return len(o.run) == 0 && len(r.run) == 0 || slices.Equal(o.where, r.where) && len(o.run) > 0 && len(r.run) > 0
		})
		if i < 0 {
			out = append(out, r)
			continue
		}
		for _, w := range r.where {
			if !slices.Contains(out[i].where, w) {
				out[i].where = append(out[i].where, w)
			}
		}
		out[i].run = append(out[i].run, r.run...)
	}
	return out
}

func runTests(ctx context.Context, cwd string, runs []*testRun, times int, more []string, note string) (*taskAnswer, error) {
	begin := time.Now()
	output := make(map[testKey]*strings.Builder)
	ran, failed, skipped := make(map[testKey]int), make(map[testKey]int), make(map[testKey]int)
	started := make(map[testKey]int)
	took := make(map[testKey]float64)
	dirs := make(map[string]string) // of packages
	reported := make(map[string]string)
	var order []testKey
	var other []string // what go says outside of any test
	broken := false
	for _, r := range runs {
		now := []string{"test", "-json", "-fullpath"}
		if times > 1 {
			now = append(now, "-count="+strconv.Itoa(times))
		}
		if len(r.run) > 0 {
			now = append(now, "-run="+strings.Join(r.run, "|"))
		}
		now = append(append(now, more...), r.where...)
		if len(r.suite) > 0 {
			now = append(now, "-testify.m=^("+strings.Join(r.suite, "|")+")$")
		}
		cmd := exec.CommandContext(ctx, "go", now...)
		cmd.Dir = r.dir
		cmd.WaitDelay = 5 * time.Second // a test may leave a program running that holds the pipe
		var stderr bytes.Buffer
		cmd.Stderr = &stderr
		pipe, err := cmd.StdoutPipe()
		if err != nil {
			return nil, err
		}
		if err := cmd.Start(); err != nil {
			return nil, err
		}
		in := bufio.NewReader(pipe)
		for {
			line, readErr := in.ReadBytes('\n')
			var e testEvent
			if len(line) > 0 && json.Unmarshal(line, &e) == nil {
				if e.Package == "" {
					e.Package = e.ImportPath // of a build; "path [path.test]" for a package with its tests
				}
				key := testKey{e.Package, e.Test}
				switch e.Action {
				case "run":
					started[key]++
					// Of several tries the first that failed is told.
					if failed[key] == 0 {
						delete(output, key)
					}
				case "output", "build-output":
					if failed[key] > 0 && e.Test != "" {
						break
					}
					if output[key] == nil {
						output[key] = new(strings.Builder)
					}
					if output[key].Len() < 1<<20 {
						output[key].WriteString(e.Output)
					}
				case "pass", "fail", "skip", "build-fail":
					took[key] = max(took[key], e.Elapsed)
					ran[key]++
					if e.Action == "skip" {
						skipped[key]++
					} else if e.Action != "pass" {
						if failed[key] == 0 {
							order = append(order, key)
						}
						failed[key]++
					}
				}
			} else if text := strings.TrimSpace(string(line)); text != "" {
				other = append(other, text)
			}
			if readErr != nil {
				break
			}
		}
		if err := cmd.Wait(); err != nil {
			broken = true
		}
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		for line := range strings.Lines(stderr.String()) {
			if line = strings.TrimSpace(line); line != "" && !strings.HasPrefix(line, "go: downloading") {
				other = append(other, line)
			}
		}
		if packages, err := listPackages(ctx, r.dir, r.where[0]); err == nil {
			for _, p := range packages {
				dirs[p.path] = p.dir
			}
			if len(r.where) > 1 {
				for _, w := range r.where[1:] {
					if packages, err := listPackages(ctx, r.dir, w); err == nil {
						for _, p := range packages {
							dirs[p.path] = p.dir
						}
					}
				}
			}
		}
	}

	// A test that ends its program, or is running when it dies, gets no verdict.
	var open []testKey
	for k, n := range started {
		if ran[k] < n && failed[k] == 0 {
			open = append(open, k)
		}
	}
	slices.SortFunc(open, func(a, b testKey) int { return cmp.Or(cmp.Compare(a.pkg, b.pkg), cmp.Compare(a.test, b.test)) })
	cut := make(map[testKey]bool)
	for _, k := range open {
		failed[k]++
		cut[k] = true
	}
	order = append(open, order...)

	hasFailedPart := func(k testKey) bool {
		for f := range failed {
			if f.pkg == k.pkg && f.test != k.test && (k.test == "" || strings.HasPrefix(f.test, k.test+"/")) {
				return true
			}
		}
		return false
	}
	failures := []failedTestRun{}
	for _, k := range order {
		text := ""
		if b := output[k]; b != nil {
			text = b.String()
		}
		crash := strings.Contains(text, "panic: ") || strings.Contains(text, "fatal error: ") || strings.Contains(text, "WARNING: DATA RACE")
		pkg, _, _ := strings.Cut(k.pkg, " [")
		if hasFailedPart(k) && !crash {
			continue
		}
		lines, path, line := whatFailed(text, cwd)
		if k.test == "" && len(lines) == 0 {
			if len(failures) > 0 && slices.ContainsFunc(failures, func(f failedTestRun) bool { return f.Package == pkg }) || slices.ContainsFunc(order, func(o testKey) bool { return o != k && strings.HasPrefix(o.pkg, k.pkg+" [") }) {
				continue // told already
			}
			if dep := buildThatFailed(text); dep != "" {
				continue
			}
			lines = []string{"failed without a word"}
		}
		if cut[k] && !crash {
			lines = append(lines, "did not finish: the program of the tests ended before it")
		}
		if key := pkg + strings.Join(lines, "\n"); k.test == "" && reported[key] != "" {
			continue // a package is built once with and once without its tests
		} else {
			reported[key] = "told"
		}
		if path == "" && k.test != "" {
			path, line = declaredIn(dirs[pkg], k.test)
		}
		f := failedTestRun{Package: pkg, Test: k.test, Line: line, Output: strings.Join(lines, "\n"), Failed: failed[k], Runs: max(ran[k], failed[k])}
		if path != "" {
			f.Path = relative(cwd, path)
		}
		failures = append(failures, f)
	}
	passed, skips, packages := 0, 0, 0
	var slow []testKey
	hasParts := make(map[testKey]bool)
	for k := range ran {
		for i, c := range k.test {
			if c == '/' {
				hasParts[testKey{k.pkg, k.test[:i]}] = true
			}
		}
	}
	for k, n := range ran {
		if k.test == "" {
			if skipped[k] == 0 && !strings.Contains(k.pkg, " [") {
				packages++
			}
			continue
		}
		if hasParts[k] {
			// its parts count
		} else if skipped[k] == n {
			skips++
		} else if failed[k] == 0 {
			passed++
		}
		if !strings.Contains(k.test, "/") && took[k] >= 5 {
			slow = append(slow, k)
		}
	}
	if broken && len(failures) == 0 {
		return nil, fmt.Errorf("the tests did not run:\n%s", strings.Join(other[max(0, len(other)-12):], "\n"))
	}
	var text strings.Builder
	switch {
	case len(failures) > 0:
		fmt.Fprintf(&text, "%d failed, %d passed", len(failures), passed)
	case passed+skips == 0:
		text.WriteString("No test ran")
	default:
		fmt.Fprintf(&text, "%s passed", plural(passed, "test", "tests"))
	}
	if skips > 0 {
		fmt.Fprintf(&text, ", %d skipped", skips)
	}
	fmt.Fprintf(&text, " in %s, %.1f s", plural(packages, "package", "packages"), time.Since(begin).Seconds())
	if times > 1 {
		fmt.Fprintf(&text, ", each %d times", times)
	}
	text.WriteString(".\n" + note)
	for i, f := range failures {
		if i == mostShown {
			fmt.Fprintf(&text, "and %d more\n", len(failures)-i)
			break
		}
		name := cmp.Or(f.Test, f.Package)
		if f.Path != "" {
			fmt.Fprintf(&text, "\n%s:%d: %s", f.Path, f.Line, name)
		} else {
			fmt.Fprintf(&text, "\n%s", name)
		}
		if times > 1 && f.Test != "" {
			fmt.Fprintf(&text, " (failed %d of %d times)", f.Failed, f.Runs)
		}
		text.WriteByte('\n')
		for l := range strings.Lines(f.Output) {
			text.WriteString("  " + strings.TrimRight(l, "\n") + "\n")
		}
	}
	if len(slow) > 0 {
		slices.SortFunc(slow, func(a, b testKey) int { return cmp.Compare(took[b], took[a]) })
		text.WriteString("\nSlowest:")
		for i, k := range slow[:min(len(slow), 5)] {
			if i > 0 {
				text.WriteByte(',')
			}
			fmt.Fprintf(&text, " %s %.1f s", k.test, took[k])
		}
		text.WriteByte('\n')
	}
	return &taskAnswer{len(failures) == 0, text.String(), map[string]any{"passed": passed, "failed": failures, "skipped": skips, "seconds": time.Since(begin).Seconds()}}, nil
}

var (
	testChatter = regexp.MustCompile(`^\s*(=== (RUN|PAUSE|CONT|NAME|ATTR|ARTIFACTS)\b|--- (FAIL|PASS|SKIP|BENCH): )|^(FAIL|PASS|ok|coverage:|exit status \d+|testing: warning:)(\s|$)`)
	placeInText = regexp.MustCompile(`(?:^|\s)((?:[A-Za-z]:)?[^\s:]+\.(?:go|s)):(\d+)`)
	stackFrame  = regexp.MustCompile(`^\t(.+\.(?:go|s)):(\d+)(?: \+0x[0-9a-f]+)?$`)
	failedDep   = regexp.MustCompile(`(?m)^FAIL\t(\S+) \[(build|setup) failed\]$`)
)

func buildThatFailed(text string) string {
	if m := failedDep.FindStringSubmatch(text); m != nil {
		return m[1]
	}
	return ""
}

// whatFailed keeps what tells about a failure of what a test printed, and finds its place: the first in
// the project.
func whatFailed(text, cwd string) (kept []string, path string, line int) {
	outside := func(file string) bool {
		slash := filepath.ToSlash(file)
		return strings.Contains(slash, "/pkg/mod/") || strings.Contains(slash, "/vendor/") || strings.HasPrefix(slash, "_testmain.go") || strings.HasPrefix(slash, filepath.ToSlash(goroot())+"/")
	}
	take := func(file, n string) {
		if path != "" || outside(file) {
			return
		}
		file = filepath.FromSlash(file)
		if !filepath.IsAbs(file) {
			file = filepath.Join(cwd, file)
			if _, err := os.Stat(file); err != nil {
				return
			}
		}
		path = file
		line, _ = strconv.Atoi(n)
	}
	lines := strings.Split(strings.TrimRight(text, "\n"), "\n")
	crash, goroutines := false, 0
	for i := 0; i < len(lines); i++ {
		l := strings.TrimRight(lines[i], " \r")
		if testChatter.MatchString(l) || l == "" || strings.HasPrefix(l, "# ") {
			continue
		}
		if strings.HasPrefix(l, "panic: ") || strings.HasPrefix(l, "fatal error: ") || strings.Contains(l, "WARNING: DATA RACE") {
			if !crash {
				path = "" // the place of the crash counts, not what was printed before
			}
			crash = true
		}
		if crash {
			if strings.HasPrefix(l, "goroutine ") {
				goroutines++
				if goroutines > 1 {
					break // the first is the one that failed
				}
				continue
			}
			// A function and its place take two lines; those of libraries are left out.
			if i+1 < len(lines) {
				next := strings.TrimLeft(strings.TrimRight(lines[i+1], "\r"), " ")
				if !strings.HasPrefix(next, "\t") {
					next = "\t" + next
				}
				if m := stackFrame.FindStringSubmatch(next); m != nil {
					i++
					if !outside(m[1]) {
						take(m[1], m[2])
						name := strings.TrimSpace(l)
						if at := strings.LastIndexByte(name, '('); at > 0 && !strings.HasPrefix(name, "created by") {
							name = name[:at]
						}
						kept = append(kept, fmt.Sprintf("at %s  %s:%s", name, relative(cwd, filepath.FromSlash(m[1])), m[2]))
					}
					continue
				}
			}
		} else if m := placeInText.FindStringSubmatch(l); m != nil {
			take(m[1], m[2])
			if slash := filepath.ToSlash(m[1]); slash != m[1] {
				l = strings.Replace(l, m[1], slash, 1)
			}
		}
		l = strings.ReplaceAll(l, cwd+string(filepath.Separator), "")
		if slashCwd := filepath.ToSlash(cwd) + "/"; slashCwd != cwd+string(filepath.Separator) {
			l = strings.ReplaceAll(l, slashCwd, "")
		}
		kept = append(kept, l)
	}
	const most = 40
	if len(kept) > most {
		n := len(kept) - most
		kept = append(append(slices.Clone(kept[:most/2]), fmt.Sprintf("... %d lines left out ...", n)), kept[len(kept)-most/2:]...)
	}
	for i, l := range kept {
		if len(l) > 500 {
			kept[i] = strings.ToValidUTF8(l[:500], "") + "..."
		}
	}
	// Tests indent what they print.
	indent := -1
	for _, l := range kept {
		if n := len(l) - len(strings.TrimLeft(l, " ")); indent < 0 || n < indent {
			indent = n
		}
	}
	for i := range kept {
		kept[i] = kept[i][max(indent, 0):]
	}
	return kept, path, line
}

// declaredIn finds the function of a test, for a failure that names no place.
func declaredIn(dir, test string) (string, int) {
	name, _, _ := strings.Cut(test, "/")
	files, _ := filepath.Glob(filepath.Join(dir, "*_test.go"))
	for _, path := range files {
		fset := token.NewFileSet()
		f, _ := parser.ParseFile(fset, path, nil, parser.SkipObjectResolution)
		if f == nil {
			continue
		}
		for _, d := range f.Decls {
			if fn, ok := d.(*ast.FuncDecl); ok && fn.Recv == nil && fn.Name.Name == name {
				return path, fset.Position(fn.Name.Pos()).Line
			}
		}
	}
	return "", 0
}

var goroot = sync.OnceValue(func() string {
	out, err := exec.Command("go", "env", "GOROOT").Output()
	if root := strings.TrimSpace(string(out)); err == nil && root != "" {
		return root
	}
	return "/usr/local/go"
})
