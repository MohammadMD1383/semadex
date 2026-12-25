// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import "context"

// SemadexEach type-checks packages and lets go of each after do saw it. It calls do concurrently.
func (s *Snapshot) SemadexEach(ctx context.Context, ids []PackageID, do func(*Package)) error {
	return s.forEachPackage(ctx, ids, nil, func(_ int, pkg *Package) { do(pkg) })
}
