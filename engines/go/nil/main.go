// Semadex-go-nil runs NilAway, which follows nil values through functions and packages, on the
// packages named. It is a tool for `go vet`, so that go remembers what was checked before.
//
// NilAway can't see every guard, so what it reports is possible, not certain.
package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"

	"go.uber.org/nilaway"
	"go.uber.org/nilaway/config"
	"golang.org/x/tools/go/analysis"
	"golang.org/x/tools/go/analysis/unitchecker"
)

func main() {
	// How go vet calls its tools: -V=full, -flags, or flags and one configuration file.
	last := os.Args[len(os.Args)-1]
	if len(os.Args) > 1 && (strings.HasPrefix(last, "-") || strings.HasSuffix(last, ".cfg")) {
		config.Analyzer.Flags.Set(config.PrettyPrintFlag, "false")
		config.Analyzer.Flags.Set(config.GroupErrorMessagesFlag, "false") // the first of a group could be a test
		nilaway.Analyzer.Run = only(nilaway.Analyzer.Run)
		unitchecker.Main(config.Analyzer, nilaway.Analyzer)
	}
	if err := vet(os.Args[1:]); err != nil {
		if exit, ok := err.(*exec.ExitError); ok {
			os.Exit(exit.ExitCode())
		}
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func vet(packages []string) error {
	self, err := os.Executable()
	if err != nil {
		return err
	}
	list := exec.Command("go", "list", "-m")
	list.Stderr = os.Stderr
	modules, err := list.Output()
	if err != nil {
		return err
	}
	if len(packages) == 0 {
		packages = []string{"./..."}
	}
	// Libraries are taken as they are.
	ours := "-" + config.Analyzer.Name + "." + config.IncludePkgsFlag + "=" + strings.Join(strings.Fields(string(modules)), ",")
	dir, err := os.MkdirTemp("", "semadex-nil-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(dir)
	flags, err := withoutTests(dir, packages)
	if err != nil {
		return err
	}
	cmd := exec.Command("go", append(append([]string{"vet", "-vettool=" + self, ours}, flags...), packages...)...)
	var out bytes.Buffer
	cmd.Stdout, cmd.Stderr = os.Stdout, &out
	failed := cmd.Run()
	files, err := sources(packages)
	if err != nil {
		fmt.Fprint(os.Stderr, out.String())
		return err
	}
	// Findings are possible, not certain, so they alone don't fail.
	only := true
	for _, line := range tidy(strings.Split(strings.ReplaceAll(strings.TrimSpace(out.String()), "\r\n", "\n"), "\n"), files) {
		only = only && head.MatchString(line)
		fmt.Fprintln(os.Stderr, line)
	}
	if _, exited := failed.(*exec.ExitError); exited && only && out.Len() > 0 {
		return nil
	}
	return failed
}

// withoutTests returns a flag that hides the tests from go vet. They would be left out in the end,
// and to check them go compiles most packages once more: in a large project that takes most of the
// time and many gigabytes in the temporary folder.
func withoutTests(dir string, packages []string) ([]string, error) {
	if strings.Contains(os.Getenv("GOFLAGS"), "-overlay") || slices.ContainsFunc(packages, func(a string) bool { return strings.HasPrefix(a, "-") }) {
		return nil, nil
	}
	list := exec.Command("go", append([]string{"list", "-e", "-f", `{{$d := .Dir}}{{range .TestGoFiles}}{{$d}}/{{.}}{{"\n"}}{{end}}{{range .XTestGoFiles}}{{$d}}/{{.}}{{"\n"}}{{end}}`}, packages...)...)
	list.Stderr = os.Stderr
	out, err := list.Output()
	if err != nil {
		return nil, err
	}
	hidden := make(map[string]string)
	for line := range strings.Lines(string(out)) {
		if line = strings.TrimSpace(line); line != "" {
			hidden[filepath.FromSlash(line)] = ""
		}
	}
	overlay, err := json.Marshal(map[string]any{"Replace": hidden})
	if err != nil {
		return nil, err
	}
	path := filepath.Join(dir, "overlay.json")
	return []string{"-overlay=" + path}, os.WriteFile(path, overlay, 0o600)
}

// sources maps the last two parts of the path of each source file to the path from here, or to ""
// if several files have the same.
func sources(packages []string) (map[string]string, error) {
	list := exec.Command("go", append([]string{"list", "-f", `{{$d := .Dir}}{{range .GoFiles}}{{$d}}/{{.}}{{"\n"}}{{end}}{{range .CgoFiles}}{{$d}}/{{.}}{{"\n"}}{{end}}`}, packages...)...)
	list.Stderr = os.Stderr
	out, err := list.Output()
	if err != nil {
		return nil, err
	}
	here, err := os.Getwd()
	if err != nil {
		return nil, err
	}
	files := make(map[string]string)
	for line := range strings.Lines(string(out)) {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		path := filepath.FromSlash(line)
		rel, err := filepath.Rel(here, path)
		if err != nil {
			rel = path
		}
		short := filepath.Base(filepath.Dir(path)) + "/" + filepath.Base(path)
		if _, twice := files[short]; twice {
			rel = ""
		}
		files[short] = filepath.ToSlash(rel)
	}
	return files, nil
}

var (
	place    = regexp.MustCompile(`((?:[A-Za-z]:)?[^\s:` + "`" + `"'()]+[/\\][^\s/\\:` + "`" + `"'()]+\.go):(\d+)(:\d+)?`)
	assigned = regexp.MustCompile("to `[^`]+` at (\\S+?);?(?: |$)")
	head     = regexp.MustCompile(`^(.+?\.go):(\d+)(:\d+)?: (warning: possible nil: .*)$`)
)

// tidy gives the places in findings their path from here. NilAway knows two parts of it, and go
// vet only the name of a file in another package. A place found from several packages is told once.
func tidy(lines []string, files map[string]string) []string {
	var out []string
	seen := make(map[string]bool)
	values := make(map[string]int) // where a value was assigned, to its line in out
	more := make(map[int][]string)
	g := newGuards()
	for _, line := range lines {
		m := head.FindStringSubmatch(line)
		if m == nil {
			if !strings.HasPrefix(line, "#") && line != "" {
				out = append(out, line)
			}
			continue
		}
		file, text := filepath.ToSlash(m[1]), m[4]
		text = place.ReplaceAllStringFunc(text, func(s string) string {
			p := place.FindStringSubmatch(s)
			norm := strings.ReplaceAll(p[1], "\\", "/")
			parts := strings.Split(norm, "/")
			short := norm
			if len(parts) >= 2 {
				short = parts[len(parts)-2] + "/" + parts[len(parts)-1]
			}
			if full := files[short]; full != "" {
				return full + ":" + p[2] + p[3]
			}
			return norm + ":" + p[2] + p[3]
		})
		if _, err := os.Stat(filepath.FromSlash(file)); err != nil {
			for _, p := range regexp.MustCompile(`((?:[A-Za-z]:)?\S+\.go):(\d+)`).FindAllStringSubmatch(text, -1) {
				if p[2] == m[2] && filepath.Base(filepath.FromSlash(p[1])) == filepath.Base(filepath.FromSlash(file)) {
					file = filepath.ToSlash(p[1])
				}
			}
		}
		at := file + ":" + m[2] + m[3]
		steps := strings.TrimPrefix(text, "warning: possible nil: ")
		if seen[at] || g.ruledOut(steps) {
			continue
		}
		seen[at] = true
		// One value used in several places is one finding.
		key := g.variable(steps)
		if from, _, ok := strings.Cut(steps, ": literal `nil` returned"); ok {
			key = from
		} else if v := assigned.FindAllStringSubmatch(text, -1); v != nil {
			key = file + " " + v[len(v)-1][1]
		}
		if key != "" {
			if i, ok := values[key]; ok {
				place := m[2]
				if !strings.HasPrefix(out[i], file+":") {
					place = file + ":" + m[2]
				}
				if !slices.Contains(more[i], place) {
					more[i] = append(more[i], place)
				}
				continue
			}
			values[key] = len(out)
			more[len(out)] = []string{m[2]}
		}
		out = append(out, at+": "+text)
	}
	for i, lines := range more {
		if len(lines) > 1 {
			out[i] += "; the same value is used in line " + strings.Join(lines[1:], ", ")
		}
	}
	return out
}

var (
	header = regexp.MustCompile(`(?s)^Potential nil panic detected\. Observed nil flow from source to dereference point:\s*`)
	step   = regexp.MustCompile(`\n\s*- `)
)

// only leaves out what is no problem of the program: values that tests alone pass, and slices,
// which may be nil. Each place is reported once, in one line.
func only(run func(*analysis.Pass) (any, error)) func(*analysis.Pass) (any, error) {
	return func(pass *analysis.Pass) (any, error) {
		quiet := *pass
		seen := make(map[string]bool)
		quiet.Report = func(d analysis.Diagnostic) {
			place := pass.Fset.Position(d.Pos).String()
			text := header.ReplaceAllString(d.Message, "")
			if text == d.Message || strings.Contains(place, "_test.go:") || strings.Contains(text, "_test.go:") || strings.Contains(text, "sliced into") || seen[place] {
				return
			}
			seen[place] = true
			text = strings.TrimPrefix(strings.TrimSpace(text), "- ")
			d.Message = "warning: possible nil: " + strings.ReplaceAll(step.ReplaceAllString(text, "; then "), " via the assignment(s):; then ", " via ")
			pass.Report(d)
		}
		return run(&quiet)
	}
}
