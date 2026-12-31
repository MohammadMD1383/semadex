// Part of semadex, not of gopls. See engines/go/README.md.

package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestSemadexVerify(t *testing.T) {
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "go.mod"), []byte("module example.com/v\n\ngo 1.26\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "main.go"), []byte("package main\n\nfunc main() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Chdir(dir)
	if code := runSemadexVerify([]string{"./..."}); code != 0 {
		t.Fatalf("expected verify to pass, got %d", code)
	}
	if err := os.WriteFile(filepath.Join(dir, "main.go"), []byte("package main\n\nfunc main() { missing() }\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if code := runSemadexVerify([]string{"./..."}); code == 0 {
		t.Fatalf("expected verify to fail on compile error")
	}
}
