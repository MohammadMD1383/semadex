// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"log"
	"os"
	"path/filepath"
	"regexp"
	"sync"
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

// modcacheState holds the index of a module cache, which tells the packages that a file could import.
// Making it reads every package in there: minutes of work for a full cache, and up to 100 MB. So all
// views share one, nothing starts before somebody asks, and only one update runs at a time.
type modcacheState struct {
	gomodcache string

	mu      sync.Mutex
	views   int
	index   *modindex.Index
	err     error
	stale   bool          // something may have been downloaded since
	updated time.Time     // when the last update began
	running chan struct{} // closed when the update is done, nil if there is none
}

var modcacheStates struct {
	mu sync.Mutex
	by map[string]*modcacheState
}

// newModcacheState returns the state for a view, which has to call stopTimer when it is done.
func newModcacheState(gomodcache string) *modcacheState {
	all := &modcacheStates
	all.mu.Lock()
	defer all.mu.Unlock()
	s := all.by[gomodcache]
	if s == nil {
		s = &modcacheState{gomodcache: gomodcache}
		if all.by == nil {
			all.by = make(map[string]*modcacheState)
		}
		all.by[gomodcache] = s
	}
	s.mu.Lock()
	s.views++
	s.stale = true
	s.mu.Unlock()
	return s
}

func (s *modcacheState) stopTimer() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.views--; s.views == 0 {
		s.index, s.err = nil, nil
	}
}

// getIndex returns the index, an older one if bringing it up to date takes long.
func (s *modcacheState) getIndex() (*modindex.Index, error) {
	s.mu.Lock()
	if s.index == nil {
		s.index, s.err = modindex.Read(s.gomodcache)
	}
	if s.running == nil && (s.stale || s.index == nil || time.Since(s.updated) > 5*time.Minute) {
		s.stale, s.updated, s.running = false, time.Now(), make(chan struct{})
		go s.update(s.running)
	}
	patience := 3 * time.Second
	if s.index == nil {
		patience = 30 * time.Second
	}
	running := s.running
	s.mu.Unlock()
	if running != nil {
		select {
		case <-running:
		case <-time.After(patience):
		}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.index, s.err
}

func (s *modcacheState) update(done chan struct{}) {
	index, err := modindex.Update(s.gomodcache)
	removeOldModcacheIndexes()
	s.mu.Lock()
	defer s.mu.Unlock()
	s.running = nil
	close(done)
	if s.views == 0 {
		return
	}
	if err == nil {
		s.index, s.err = index, nil
	} else if s.index == nil {
		s.err = err
	} else {
		log.Printf("updating the index of the module cache: %v", err)
	}
}
