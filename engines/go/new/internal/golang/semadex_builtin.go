// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"context"
	"go/types"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/protocol"
)

// withBuiltin adds what every file knows without an import, such as len and error, where its whole name is
// asked for.
func withBuiltin(ctx context.Context, snapshot *cache.Snapshot, query string, found []protocol.SymbolInformation) []protocol.SymbolInformation {
	name := strings.TrimPrefix(query, "builtin.")
	o := types.Universe.Lookup(name)
	if o == nil {
		return found
	}
	pgf, ident, err := builtinDecl(ctx, snapshot, o)
	if err != nil {
		return found
	}
	loc, err := pgf.NodeLocation(ident)
	if err != nil {
		return found
	}
	// Once its file was looked at, it is a package like others, with a strange name.
	found = slices.DeleteFunc(found, func(s protocol.SymbolInformation) bool { return s.Location == loc })
	kind := protocol.Constant
	switch o.(type) {
	case *types.Builtin:
		kind = protocol.Function
	case *types.TypeName:
		kind = protocol.Class
		if types.IsInterface(o.Type()) {
			kind = protocol.Interface
		}
	}
	return slices.Insert(found, 0, protocol.SymbolInformation{Name: name, Kind: kind, ContainerName: "builtin", Location: loc})
}
