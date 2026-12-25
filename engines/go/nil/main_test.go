package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestNil(t *testing.T) {
	program := filepath.Join(t.TempDir(), "semadex-go-nil")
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
	if out, err := cmd.CombinedOutput(); err == nil || !strings.Contains(string(out), "use/more.go:3:13: ") {
		t.Errorf("%v\n%s", err, out)
	}
}
