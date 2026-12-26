// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"context"
	"fmt"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

var willRename = &protocol.FileOperationRegistrationOptions{
	Filters: []protocol.FileOperationFilter{{Scheme: "file", Pattern: protocol.FileOperationPattern{Glob: "**"}}},
}

// WillRenameFiles returns what else has to change when a file or folder moves.
func (s *server) WillRenameFiles(ctx context.Context, params *protocol.RenameFilesParams) (*protocol.WorkspaceEdit, error) {
	if len(params.Files) != 1 {
		return nil, fmt.Errorf("give one file or folder at a time")
	}
	from, to := params.Files[0].OldURI, params.Files[0].NewURI
	_, snapshot, release, err := s.session.FileOf(ctx, from)
	if err != nil {
		return nil, err
	}
	defer release()
	changes, err := golang.SemadexMove(ctx, snapshot, from.Path(), to.Path(), func(wanted func(protocol.DocumentURI, []byte) bool, do func(*cache.Snapshot) error) error {
		builds, err := s.session.SemadexOtherBuilds(ctx, snapshot, wanted)
		if err != nil {
			return err
		}
		for _, b := range builds {
			if err := s.session.SemadexIn(ctx, b, do); err != nil {
				return fmt.Errorf("with %s: %w", describe(b), err)
			}
		}
		return nil
	})
	if err != nil {
		return nil, refusal(s, err)
	}
	return protocol.NewWorkspaceEdit(changes...), nil
}
