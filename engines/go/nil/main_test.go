package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func exe(path string) string {
	if runtime.GOOS == "windows" {
		return path + ".exe"
	}
	return path
}

func TestNil(t *testing.T) {
	program := exe(filepath.Join(t.TempDir(), "semadex-go-nil"))
	if out, err := exec.Command("go", "build", "-o", program, ".").CombinedOutput(); err != nil {
		t.Fatalf("%s", out)
	}
	dir := t.TempDir()
	for name, text := range map[string]string{
		"go.mod":          "module example.com/m\n\ngo 1.26\n",
		"store/store.go":  "package store\n\ntype Item struct{ Name string }\n\nfunc Find(ok bool) *Item {\n\tif ok {\n\t\treturn &Item{}\n\t}\n\treturn nil\n}\n",
		"use/use.go":      "package use\n\nimport \"example.com/m/store\"\n\nfunc Bad() string { return store.Find(false).Name }\n\nfunc Good() string {\n\tif i := store.Find(true); i != nil {\n\t\treturn i.Name\n\t}\n\treturn \"\"\n}\n",
		"use/use_test.go": "package use\n\nimport (\n\t\"testing\"\n\n\t\"example.com/m/store\"\n)\n\nfunc Test(t *testing.T) { _ = store.Find(true).Name }\n",
	} {
		os.MkdirAll(filepath.Join(dir, filepath.Dir(name)), 0o755)
		if err := os.WriteFile(filepath.Join(dir, name), []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	cmd := exec.Command(program, "./...")
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Error(err)
	}
	var found []string
	for line := range strings.Lines(string(out)) {
		if strings.Contains(line, ".go:") {
			found = append(found, line)
		}
	}
	if len(found) != 1 || !strings.HasPrefix(found[0], "use/use.go:5:28: warning: possible nil: ") || !strings.Contains(found[0], "store/store.go:9:9: literal `nil` returned") {
		t.Errorf("%s", out)
	}

	// Code that doesn't compile fails.
	os.WriteFile(filepath.Join(dir, "use/more.go"), []byte("package use\n\nvar x int = \"\"\n"), 0o644)
	cmd = exec.Command(program, "./...")
	cmd.Dir = dir
	if out, err := cmd.CombinedOutput(); err == nil || !strings.Contains(filepath.ToSlash(string(out)), "use/more.go:3:13: ") {
		t.Errorf("%v\n%s", err, out)
	}
}

// Every function named Bad is reported, and no other.
func TestGuards(t *testing.T) {
	program := exe(filepath.Join(t.TempDir(), "semadex-go-nil"))
	if out, err := exec.Command("go", "build", "-o", program, ".").CombinedOutput(); err != nil {
		t.Fatalf("%s", out)
	}
	dir := t.TempDir()
	os.WriteFile(filepath.Join(dir, "go.mod"), []byte("module example.com/m\n\ngo 1.26\n"), 0o644)
	source := `package m

type T struct{ N int }

type state int

const (
	missing state = iota
	present
	stale
)

func find(n int) (*T, int) {
	if n > 3 {
		return nil, -1
	}
	return &T{}, n
}

func ask(n int) (state, *T) {
	if n > 3 {
		return missing, nil
	}
	return present, &T{}
}

func has(n int) (*T, bool) {
	if n > 3 {
		return nil, false
	}
	return &T{}, true
}

func GoodNumber(n int) int {
	t, at := find(n)
	if at > -1 {
		return t.N
	}
	return 0
}

func GoodLeft(n int) int {
	t, at := find(n)
	if at < 0 || n == 9 {
		return 0
	}
	return t.N
}

func BadNumber(n int) int {
	t, at := find(n)
	if at < 5 {
		return t.N
	}
	return 0
}

func BadAgain(n int) int {
	t, at := find(n)
	at = n
	if at > -1 {
		return t.N
	}
	return 0
}

func BadLeft(n int) int {
	t, at := find(n)
	if at < 0 && n == 9 {
		return 0
	}
	return t.N
}

func GoodSwitch(n int) int {
	s, t := ask(n)
	switch s {
	case missing:
		return 0
	case present, stale:
		return t.N
	}
	return 0
}

func BadSwitch(n int) int {
	s, t := ask(n)
	switch s {
	case missing, stale:
		return t.N
	}
	return 0
}

func GoodFlag(n int) int {
	if t, ok := has(n); ok && n > 1 {
		return t.N
	}
	return 0
}

func BadFlag(n int) int {
	if t, ok := has(n); ok || n > 1 {
		return t.N
	}
	return 0
}

func each(f func(int)) { f(1) }

func GoodClosure() int {
	var t *T
	each(func(n int) { t = &T{n} })
	return t.N
}

func BadClosure() int {
	var t *T
	each(func(n int) { t := &T{n}; _ = t })
	return t.N
}

func GoodLoop(list []*T) int {
	var last *T
	for _, t := range list {
		last = t
	}
	return last.N
}

func BadNever(n int) int {
	var t *T
	if n > 3 {
		return t.N
	}
	return 0
}

func GoodElement(m map[int]*T, n int) int { return m[n].N }

var registered, forgotten *T

func Register(t *T) { registered = t }

func GoodGlobal() int { return registered.N }

func BadGlobal() int { return forgotten.N }

func GoodDropped(n int) int {
	t, _ := has(n)
	return t.N
}

type source interface{ Get() *T }

type none struct{}

func (none) Get() *T { return nil }

type some struct{ n int }

func (s some) Get() *T { return &T{s.n} }

var _, _ source = none{}, some{}

func GoodStub(s source) int { return s.Get().N }
`
	os.WriteFile(filepath.Join(dir, "m.go"), []byte(source), 0o644)
	cmd := exec.Command(program, "./...")
	cmd.Dir = dir
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Error(err)
	}
	found := make(map[string]bool)
	for line := range strings.Lines(string(out)) {
		if n, _, ok := strings.Cut(strings.TrimPrefix(line, "m.go:"), ":"); ok && strings.HasPrefix(line, "m.go:") {
			_, more, _ := strings.Cut(strings.TrimSpace(line), "; the same value is used in line ")
			for _, n := range append(strings.Split(more, ", "), n) {
				if n == "" {
					continue
				}
				before := strings.Join(strings.Split(source, "\n")[:number(n)], "\n")
				name := before[strings.LastIndex(before, "\nfunc ")+6:]
				if at := strings.Index(name, "("); at > 0 {
					found[name[:at]] = true
				}
			}
		}
	}
	for part := range strings.SplitSeq(source, "\nfunc ") {
		name, _, _ := strings.Cut(part, "(")
		if want := strings.HasPrefix(name, "Bad"); (want || strings.HasPrefix(name, "Good")) && found[name] != want {
			t.Errorf("%s: %v", name, found[name])
		}
	}
	if t.Failed() {
		t.Logf("%s", out)
	}
}
