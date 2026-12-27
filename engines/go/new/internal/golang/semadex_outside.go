// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"fmt"
	"path/filepath"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/protocol"
)

// noPackage is the error about a file that no build of the project has, with what leaves it out.
func noPackage(ctx context.Context, snapshot *cache.Snapshot, uri protocol.DocumentURI) error {
	msg := filepath.Base(uri.Path()) + " is not in the build"
	if fh, err := snapshot.ReadFile(ctx, uri); err == nil {
		if pgf, err := snapshot.ParseGo(ctx, fh, parsego.Header); err == nil {
			for _, g := range pgf.File.Comments {
				for _, c := range g.List {
					if strings.HasPrefix(c.Text, "//go:build ") && c.Pos() < pgf.File.Package {
						return fmt.Errorf("%s because of `%s`, so nothing is known about its names", msg, c.Text)
					}
				}
			}
		}
	}
	return fmt.Errorf("%s, so nothing is known about its names", msg)
}
