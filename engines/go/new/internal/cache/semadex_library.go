// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"fmt"
	"os"
	"strings"
	"unsafe"
	"weak"

	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A libraryText is the content of a file in the module cache. Gopls keeps the content of every
// file it ever read, 200 MB for a project with large dependencies. Files of the module cache never
// change, so they can be read again when somebody asks and the garbage collector took them.
type libraryText struct {
	first weak.Pointer[byte]
	size  int
}

func inModuleCache(uri protocol.DocumentURI) bool { return strings.Contains(string(uri), "@v") }

func newLibraryText(content []byte) *libraryText {
	return &libraryText{weak.Make(unsafe.SliceData(content)), len(content)}
}

func (l *libraryText) content(uri protocol.DocumentURI, hash file.Hash) ([]byte, error) {
	if p := l.first.Value(); p != nil {
		return unsafe.Slice(p, l.size), nil
	}
	content, err := os.ReadFile(uri.Path())
	if err != nil {
		return nil, err
	}
	if file.HashOf(content) != hash {
		return nil, fmt.Errorf("%s changed, although it is in the module cache", uri.Path())
	}
	return content, nil
}
