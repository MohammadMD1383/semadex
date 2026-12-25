// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"context"

	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// SemadexPreview returns what the snapshot would be if files had the given contents, without
// changing the view. The function returned must be called when it is no longer needed.
func (s *Snapshot) SemadexPreview(ctx context.Context, contents map[protocol.DocumentURI][]byte) (*Snapshot, func()) {
	s.AwaitInitialized(ctx)
	files := make(map[protocol.DocumentURI]file.Handle)
	for uri, content := range contents {
		kind := file.UnknownKind
		if fh, err := s.ReadFile(ctx, uri); err == nil {
			kind = s.FileKind(fh) // from the extension
		}
		files[uri] = &overlay{uri: uri, content: content, hash: file.HashOf(content), kind: kind}
	}
	preview, _ := s.clone(ctx, ctx, StateChange{Files: files}, func() {})
	return preview, func() {
		preview.cancel()
		preview.decref()
	}
}
