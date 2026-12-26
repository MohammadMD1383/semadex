// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"fmt"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestChangedLines(t *testing.T) {
	// Git resolves links; on macOS every temporary directory is below one.
	dir := filepath.Join(t.TempDir(), "link")
	if err := os.Symlink(t.TempDir(), dir); err != nil {
		t.Skip(err)
	}
	write := func(name, text string) {
		os.MkdirAll(filepath.Dir(filepath.Join(dir, name)), 0o755)
		if err := os.WriteFile(filepath.Join(dir, name), []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	git := func(args ...string) {
		cmd := exec.Command("git", append([]string{"-c", "user.name=t", "-c", "user.email=t@example.com"}, args...)...)
		cmd.Dir = dir
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("%v: %s", args, out)
		}
	}
	git("init", "-q")
	write("a.go", "1\n2\n3\n4\n5\n")
	write("sub/é b.go", "1\n--- a/x\n")
	write("gone.go", "1\n")
	write("comment.go", "// one\n2\n")
	git("add", "-A")
	git("commit", "-qm", "x")
	write("a.go", "1\ntwo\n3\n5\n6\n7\n")
	write("sub/é b.go", "1\n")
	write("comment.go", "2\n")
	write("new.go", "1\n")
	os.Remove(filepath.Join(dir, "gone.go"))
	got, err := changedLines(t.Context(), filepath.Join(dir, "sub"), "HEAD")
	if err != nil {
		t.Fatal(err)
	}
	var lines []string
	for _, path := range slices.Sorted(maps.Keys(got)) {
		l := relative(dir, path)
		if got[path] == nil {
			l += " all"
		}
		for _, r := range got[path] {
			l += fmt.Sprintf(" %d-%d", r.Start.Line, r.End.Line)
		}
		lines = append(lines, l)
	}
	want := "a.go 1-2 3-3 4-6|comment.go|gone.go 0-0|new.go all|sub/é b.go 1-1"
	if s := strings.Join(lines, "|"); s != want {
		t.Errorf("got  %s\nwant %s", s, want)
	}
	if _, err := changedLines(t.Context(), dir, "nowhere"); err == nil {
		t.Error("no error for an unknown commit")
	}
}
