// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"maps"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A coverBlock is a run of statements without a jump, as the go command counts them. Lines are
// 1-based and reach from the first to the last that has code.
type coverBlock struct {
	from, to   int
	statements int
	ran        bool
}

type coveredFile struct {
	Path       string   `json:"path"`
	Statements int      `json:"statements"`
	Run        int      `json:"run"`
	Missing    [][2]int `json:"missing"`
}

var (
	profileLine   = regexp.MustCompile(`^(.+):(\d+)\.(\d+),(\d+)\.(\d+) (\d+) (\d+)$`)
	failedTest    = regexp.MustCompile(`(?m)^--- FAIL: (\S+)`)
	failedPackage = regexp.MustCompile(`(?m)^FAIL\t(\S+)\t`)
	failedBuild   = regexp.MustCompile(`(?m)^FAIL\t(\S+) \[(.+)\]$`)
)

// coverageTask runs tests and tells which lines none of them ran.
func (s *server) coverageTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	var below, more []string
	since := ""
	for i := 0; i < len(args); i++ {
		a := args[i]
		v, isSince := strings.CutPrefix(a, "--since=")
		switch {
		case a == "--":
			more = args[i+1:]
			i = len(args)
		case isSince:
			since = v
		case a == "--since" && i+1 < len(args):
			i++
			since = args[i]
		case strings.HasPrefix(a, "-"):
			return nil, fmt.Errorf("unknown option %s; use [PATH..] [--since COMMIT] [-- GO-TEST-ARGS]", a)
		default:
			if !filepath.IsAbs(a) {
				a = filepath.Join(cwd, a)
			}
			if _, err := os.Stat(a); err != nil {
				return nil, err
			}
			below = append(below, filepath.Clean(a))
		}
	}
	if strings.HasPrefix(since, "-") {
		return nil, fmt.Errorf("%s is no commit", since)
	}
	var changed map[string][]protocol.Range
	if since != "" {
		var err error
		if changed, err = changedLines(ctx, cwd, since); err != nil {
			return nil, err
		}
	}
	// Whether a file is asked for, and which lines of it: all, if there are none.
	wanted := func(file string) ([]protocol.Range, bool) {
		if len(below) > 0 && !slices.ContainsFunc(below, func(b string) bool { return file == b || strings.HasPrefix(file, b+string(filepath.Separator)) }) {
			return nil, false
		}
		if changed == nil {
			return nil, true
		}
		lines, ok := changed[file]
		return lines, ok && (lines == nil || len(lines) > 0)
	}
	some := len(below) > 0 || changed != nil

	dir, err := os.MkdirTemp("", "semadex-coverage-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)

	blocks := make(map[string][]coverBlock)
	seen := make(map[coverPlace]int)
	var failed, notes []string
	ok, started, files := true, false, false
	chosen, total := 0, 0
	for i, v := range s.usualViews() {
		root := v.Root().Path()
		pattern := "./..."
		if _, err := os.Stat(filepath.Join(root, "go.work")); err == nil {
			pattern = "work"
		}
		packages, err := listPackages(ctx, root, pattern)
		if err != nil {
			return nil, err
		}
		if len(packages) == 0 {
			continue
		}
		var run, where []string // options and packages
		if !some {
			files = true
			run = append([]string{"-coverpkg=" + pattern}, more...)
			where = []string{pattern}
		} else {
			// Only the packages asked for are counted, and only the tests that can get there run.
			var cover []string
			changes := make(map[string][]protocol.Range)
			for _, p := range packages {
				n := len(changes)
				for _, f := range p.files {
					if lines, ok := wanted(f); ok {
						changes[f] = lines
					}
				}
				if len(changes) > n {
					cover = append(cover, p.path)
				}
			}
			if len(cover) == 0 {
				continue
			}
			files = true
			snapshot, release, err := v.Snapshot()
			if err != nil {
				return nil, err
			}
			g, err := golang.SemadexUses(ctx, []string{v.Root().Path()}, func(add func(*cache.Snapshot) error) error { return add(snapshot) })
			release()
			if err != nil {
				return nil, err
			}
			for _, d := range g.Decls {
				if d.IsTest() {
					total++
				}
			}
			tests, _ := g.Affected(changes, false)
			chosen += len(tests)
			if len(tests) == 0 {
				continue
			}
			names, dirs := make(map[string]bool), make(map[string]bool)
			for _, t := range tests {
				names[t.Name] = true
				dirs[filepath.Dir(t.Path)] = true
			}
			run = append(run, "-coverpkg="+strings.Join(cover, ","))
			if !slices.ContainsFunc(more, func(a string) bool { return strings.HasPrefix(strings.TrimLeft(a, "-"), "run") }) {
				run = append(run, "-run=^("+strings.Join(slices.Sorted(maps.Keys(names)), "|")+")$")
			}
			run = append(run, more...)
			for _, p := range packages {
				if dirs[p.dir] {
					where = append(where, p.path)
				}
			}
		}
		started = true
		// A test that panics takes the counts of its whole package along, so go on without it.
		var skip []string
		for try := range 4 {
			profile := filepath.Join(dir, fmt.Sprintf("%d-%d", i, try))
			now := append([]string{"test", "-count=1", "-coverprofile=" + profile}, run...)
			if len(skip) > 0 {
				now = slices.Insert(now, 1, "-skip=^("+strings.Join(skip, "|")+")$")
			}
			cmd := exec.CommandContext(ctx, "go", append(now, where...)...)
			cmd.Dir = root
			out, err := cmd.CombinedOutput()
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			var again []string
			if err != nil {
				ok = false
				n := len(failed)
				for _, m := range failedTest.FindAllSubmatch(out, -1) {
					if name := string(m[1]); !slices.Contains(failed, name) {
						failed = append(failed, name)
					}
				}
				for _, m := range failedBuild.FindAllSubmatch(out, -1) {
					if name := fmt.Sprintf("%s (%s)", m[1], m[2]); !slices.Contains(failed, name) {
						failed = append(failed, name)
					}
				}
				if len(failed) == 0 {
					failed = append(failed, lastLines(out, 5)...)
				}
				if bytes.Contains(out, []byte("panic: ")) && len(failed) > n {
					for _, m := range failedPackage.FindAllSubmatch(out, -1) {
						again = append(again, string(m[1]))
					}
				}
			}
			counts, readErr := os.ReadFile(profile)
			if readErr != nil && !ok && len(blocks) == 0 {
				return nil, fmt.Errorf("the tests did not run:\n%s", strings.Join(lastLines(out, 12), "\n"))
			}
			if err := readProfile(counts, packages, blocks, seen); err != nil {
				return nil, err
			}
			if len(again) == 0 {
				break
			}
			for _, name := range panicked(out, failed) {
				skip = append(skip, regexp.QuoteMeta(name))
			}
			where = again
		}
	}
	switch {
	case !files && changed != nil:
		return nil, fmt.Errorf("no code changed since %s that tests could run", since)
	case !files:
		return nil, errors.New("no Go files there, apart from tests")
	case !started:
		return &taskAnswer{true, "No test gets there, as far as the code shows, so none was run.\n", map[string]any{"files": []coveredFile{}, "statements": 0, "run": 0}}, nil
	}

	report, generated := []coveredFile{}, 0
	all, ran := 0, 0
	for _, file := range slices.Sorted(maps.Keys(blocks)) {
		lines, ok := wanted(file)
		if !ok {
			continue
		}
		src, err := os.ReadFile(file)
		if err != nil {
			continue
		}
		if f, err := parser.ParseFile(token.NewFileSet(), "", src, parser.PackageClauseOnly|parser.ParseComments); err == nil && ast.IsGenerated(f) {
			generated++
			continue
		}
		c := coverageOf(src, blocks[file], lines)
		if c.Statements == 0 {
			continue
		}
		c.Path = relative(cwd, file)
		report = append(report, c)
		all += c.Statements
		ran += c.Run
	}
	what := "statements"
	if changed != nil {
		what = "changed statements"
	}
	var text strings.Builder
	if all == 0 {
		fmt.Fprintf(&text, "There are no %s that a test could run.\n", what)
	} else {
		fmt.Fprintf(&text, "Tests run %d of %d %s, %d%%.\n", ran, all, what, ran*100/all)
	}
	if some {
		notes = append(notes, fmt.Sprintf("Ran only the %d of %d tests that can get there.", chosen, total))
	}
	if generated > 0 {
		notes = append(notes, plural(generated, "generated file is", "generated files are")+" left out.")
	}
	for _, n := range notes {
		text.WriteString(n + "\n")
	}
	if len(failed) > 0 {
		text.WriteString("Failed or panicked, so more might run:\n")
		for i, f := range failed {
			if i == 10 {
				fmt.Fprintf(&text, "  and %d more\n", len(failed)-10)
				break
			}
			text.WriteString("  " + f + "\n")
		}
	}
	gaps := slices.DeleteFunc(slices.Clone(report), func(c coveredFile) bool { return len(c.Missing) == 0 })
	slices.SortStableFunc(gaps, func(a, b coveredFile) int { return cmp.Compare(b.Statements-b.Run, a.Statements-a.Run) })
	if len(gaps) > 0 {
		text.WriteString("Lines that no test runs:\n")
	}
	for i, c := range gaps {
		if i == mostShown/2 {
			fmt.Fprintf(&text, "  and %d more files; name a file or folder, or take --json\n", len(gaps)-i)
			break
		}
		var parts []string
		for j, m := range c.Missing {
			if j == 20 {
				parts[j-1] += fmt.Sprintf(" and %d more", len(c.Missing)-j)
				break
			}
			if m[0] == m[1] {
				parts = append(parts, strconv.Itoa(m[0]))
			} else {
				parts = append(parts, fmt.Sprintf("%d-%d", m[0], m[1]))
			}
		}
		fmt.Fprintf(&text, "  %3d%%  %s: %s\n", c.Run*100/c.Statements, c.Path, strings.Join(parts, ", "))
	}
	return &taskAnswer{ok, text.String(), map[string]any{"statements": all, "run": ran, "files": report, "failed": failed}}, nil
}

type listedPackage struct {
	path, dir string
	files     []string // without tests
}

func listPackages(ctx context.Context, root, pattern string) ([]listedPackage, error) {
	cmd := exec.CommandContext(ctx, "go", "list", "-e", "-f", "{{.ImportPath}}\t{{.Dir}}\t{{join .GoFiles \"\t\"}}\t{{join .CgoFiles \"\t\"}}", pattern)
	cmd.Dir = root
	out, err := cmd.Output()
	if e, ok := err.(*exec.ExitError); ok {
		return nil, errors.New(strings.TrimSpace(string(e.Stderr)))
	} else if err != nil {
		return nil, err
	}
	var list []listedPackage
	for line := range strings.Lines(string(out)) {
		parts := strings.Split(strings.TrimRight(line, "\r\n"), "\t")
		if len(parts) < 3 || parts[1] == "" {
			continue
		}
		p := listedPackage{path: parts[0], dir: parts[1]}
		for _, f := range parts[2:] {
			if f != "" {
				p.files = append(p.files, filepath.Join(p.dir, f))
			}
		}
		list = append(list, p)
	}
	return list, nil
}

// panicked returns the tests that ended the program: the last to fail before each panic. If the
// output doesn't tell, it is one of those that failed.
func panicked(out []byte, failed []string) (names []string) {
	for rest, from := out, 0; ; {
		i := bytes.Index(rest, []byte("panic: "))
		if i < 0 {
			break
		}
		if ms := failedTest.FindAllSubmatch(out[:from+i], -1); len(ms) > 0 {
			if name := string(ms[len(ms)-1][1]); !slices.Contains(names, name) {
				names = append(names, name)
			}
		}
		from += i + 1
		rest = out[from:]
	}
	if len(names) == 0 {
		names = slices.DeleteFunc(slices.Clone(failed), func(name string) bool { return strings.Contains(name, " ") })
	}
	return names
}

func lastLines(out []byte, n int) []string {
	lines := strings.Split(strings.TrimSpace(string(out)), "\n")
	return lines[max(0, len(lines)-n):]
}

type coverPlace struct {
	file                             string
	line, column, endLine, endColumn int
}

// readProfile adds the blocks of a coverage profile. Several test programs count the same block.
func readProfile(profile []byte, packages []listedPackage, blocks map[string][]coverBlock, seen map[coverPlace]int) error {
	dirs := make(map[string]string)
	for _, p := range packages {
		dirs[p.path] = p.dir
	}
	sources := make(map[string][][]byte)
	for line := range bytes.Lines(profile) {
		m := profileLine.FindStringSubmatch(strings.TrimSpace(string(line)))
		if m == nil {
			continue // mode: set
		}
		file := m[1]
		if !filepath.IsAbs(file) {
			dir, ok := dirs[path.Dir(file)]
			if !ok {
				continue
			}
			file = filepath.Join(dir, path.Base(file))
		}
		var n [6]int
		for i := range n {
			var err error
			if n[i], err = strconv.Atoi(m[i+2]); err != nil {
				return err
			}
		}
		at := coverPlace{file, n[0], n[1], n[2], n[3]}
		if i, ok := seen[at]; ok {
			blocks[file][i].ran = blocks[file][i].ran || n[5] > 0
			continue
		}
		lines, ok := sources[file]
		if !ok {
			src, err := os.ReadFile(file)
			if err != nil {
				continue
			}
			lines = bytes.Split(src, []byte("\n"))
			sources[file] = lines
		}
		seen[at] = len(blocks[file])
		b := coverBlock{from: n[0], to: n[2], statements: n[4], ran: n[5] > 0}
		// A block begins behind the brace that opens it and ends behind the one that closes it.
		part := func(line int) string {
			if line < 1 || line > len(lines) {
				return ""
			}
			text := lines[line-1]
			from, to := 0, len(text)
			if line == n[0] {
				from = min(n[1]-1, to)
			}
			if line == n[2] {
				to = max(from, min(n[3]-1, to))
			}
			return string(text[from:to])
		}
		for b.from < b.to && !hasCode(part(b.from)) {
			b.from++
		}
		for b.to > b.from && !hasCode(part(b.to)) {
			b.to--
		}
		blocks[file] = append(blocks[file], b)
	}
	return nil
}

// hasCode reports whether a line has more than brackets and a comment.
func hasCode(line string) bool {
	line, _, _ = strings.Cut(line, "//")
	return strings.Trim(line, " \t\r{}();,") != ""
}

func coverageOf(src []byte, blocks []coverBlock, lines []protocol.Range) (c coveredFile) {
	c.Missing = [][2]int{}
	touched := func(line int) bool {
		return lines == nil || slices.ContainsFunc(lines, func(r protocol.Range) bool { return int(r.Start.Line) < line && line <= int(r.End.Line) })
	}
	missing := make(map[int]bool)
	for _, b := range blocks {
		if b.statements == 0 {
			continue
		}
		n := b.statements
		if lines != nil {
			// How many of its statements changed isn't known, but no more than lines did.
			hit := 0
			for l := b.from; l <= b.to; l++ {
				if touched(l) {
					hit++
				}
			}
			if n = min(n, hit); n == 0 {
				continue
			}
		}
		c.Statements += n
		if b.ran {
			c.Run += n
			continue
		}
		for l := b.from; l <= b.to; l++ {
			if touched(l) {
				missing[l] = true
			}
		}
	}
	text := strings.Split(string(src), "\n")
	last := 0
	for _, l := range slices.Sorted(maps.Keys(missing)) {
		if last > 0 {
			between := text[min(last, len(text)):min(l-1, len(text))]
			if !slices.ContainsFunc(between, hasCode) {
				c.Missing[len(c.Missing)-1][1] = l
				last = l
				continue
			}
		}
		c.Missing = append(c.Missing, [2]int{l, l})
		last = l
	}
	return c
}
