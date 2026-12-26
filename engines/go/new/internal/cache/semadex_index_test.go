// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRemoveOldIndexes(t *testing.T) {
	dir := t.TempDir()
	old := time.Now().Add(-2 * time.Hour)
	for name, content := range map[string]string{"index-0-1": "old", "index-0-2": "linked", "index-0-3": "young", "index-name-0-abc": "index-0-2", "index-0-other": "not ours"} {
		path := filepath.Join(dir, name)
		if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
		if name != "index-0-3" {
			os.Chtimes(path, old, old)
		}
	}
	removeOldIndexes(dir)
	left, _ := filepath.Glob(filepath.Join(dir, "*"))
	if _, err := os.Stat(filepath.Join(dir, "index-0-1")); len(left) != 4 || err == nil {
		t.Error(left)
	}
}
