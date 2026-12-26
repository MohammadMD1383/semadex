// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"os"
	"path/filepath"
	"regexp"
	"time"

	"golang.org/x/tools/internal/modindex"
)

var (
	indexFile = regexp.MustCompile(`^index-\d+-\d+$`)
	indexLink = regexp.MustCompile(`^index-name-\d+-`)
)

// removeOldIndexes deletes lists of the module cache that no list replaced lately and no link names.
// Each new library makes a new one, of up to 60 MB, and nothing else ever deletes them.
func removeOldIndexes(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	used := make(map[string]bool)
	for _, e := range entries {
		if indexLink.MatchString(e.Name()) {
			name, err := os.ReadFile(filepath.Join(dir, e.Name()))
			if err != nil {
				return
			}
			used[string(name)] = true
		}
	}
	for _, e := range entries {
		// A young one may not have its link yet, or be open.
		if i, err := e.Info(); err == nil && indexFile.MatchString(e.Name()) && !used[e.Name()] && time.Since(i.ModTime()) > time.Hour {
			os.Remove(filepath.Join(dir, e.Name()))
		}
	}
}

func removeOldModcacheIndexes() {
	if modindex.IndexDir != "" {
		removeOldIndexes(modindex.IndexDir)
	}
}
