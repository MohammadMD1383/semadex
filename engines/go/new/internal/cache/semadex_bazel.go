// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
)

// semadexPrograms returns queries for the programs in a folder. For `./...`, the driver of Bazel
// returns libraries and tests only, so what programs use would seem unused, and renames would miss it.
func semadexPrograms(root string) (queries []string) {
	last := ""
	filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			if n := d.Name(); path != root && (strings.HasPrefix(n, ".") || strings.HasPrefix(n, "_") || n == "testdata" || n == "node_modules" || n == "vendor") {
				return fs.SkipDir
			}
			return nil
		}
		if dir := filepath.Dir(path); dir != last && strings.HasSuffix(path, ".go") && !strings.HasSuffix(path, "_test.go") {
			if f, _ := parser.ParseFile(token.NewFileSet(), path, nil, parser.PackageClauseOnly); f != nil && f.Name.Name == "main" && semadexHasRule(root, path) {
				last = dir // one file finds its rule
				queries = append(queries, "file="+path)
			}
		}
		return nil
	})
	return queries
}

// semadexHasRule reports whether the BUILD file for a Go file seems to name it. Bazel would answer
// nothing at all if one of several files has no rule.
func semadexHasRule(root, path string) bool {
	for dir := filepath.Dir(path); ; dir = filepath.Dir(dir) {
		for _, name := range []string{"BUILD.bazel", "BUILD"} {
			if b, err := os.ReadFile(filepath.Join(dir, name)); err == nil {
				rel, _ := filepath.Rel(dir, path)
				return strings.Contains(string(b), `"`+filepath.ToSlash(rel)+`"`) || strings.Contains(string(b), "glob(")
			}
		}
		if dir == root || dir == filepath.Dir(dir) {
			return false
		}
	}
}
