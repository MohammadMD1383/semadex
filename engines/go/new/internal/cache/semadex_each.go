// Part of semadex, not of gopls. See engines/go/README.md.

package cache

import (
	"context"
	"crypto/sha256"
)

// SemadexEach type-checks packages and lets go of each after do saw it. It calls do concurrently.
func (s *Snapshot) SemadexEach(ctx context.Context, ids []PackageID, do func(*Package)) error {
	return s.forEachPackage(ctx, ids, nil, func(_ int, pkg *Package) { do(pkg) })
}

// SemadexKey changes when the type information of one of the packages may.
func (s *Snapshot) SemadexKey(ctx context.Context, ids []PackageID) (string, error) {
	handles, err := s.getPackageHandles(ctx, ids)
	if err != nil {
		return "", err
	}
	h := sha256.New()
	for _, id := range ids {
		if ph := handles[id]; ph != nil {
			h.Write(ph.key[:])
		}
	}
	return string(h.Sum(nil)), nil
}
