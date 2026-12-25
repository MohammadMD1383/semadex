// Part of semadex, not of gopls. See engines/go/README.md.

package fake

import "context"

// SemadexCall sends a request that is not part of the protocol.
func (e *Editor) SemadexCall(ctx context.Context, method string, params, result any) error {
	_, err := e.serverConn.Call(ctx, method, params, result)
	return err
}
