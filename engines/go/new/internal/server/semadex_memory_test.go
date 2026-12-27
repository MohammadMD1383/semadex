// Part of semadex, not of gopls. See engines/go/README.md.

package server

import "testing"

func TestLimitFollowsTheHeap(t *testing.T) {
	const mb = 1 << 20
	for _, c := range []struct{ live, machine, want int64 }{
		{100 * mb, 4000 * mb, 1600 * mb},
		{1200 * mb, 4000 * mb, 2000 * mb},
		{3000 * mb, 4000 * mb, 2400 * mb},
		{3000 * mb, 16000 * mb, 4700 * mb},
		{3000 * mb, 0, 1600 * mb}, // unknown
	} {
		if got := limitFor(c.live, c.machine); got != c.want {
			t.Errorf("limitFor(%d MB, %d MB) = %d MB, want %d MB", c.live/mb, c.machine/mb, got/mb, c.want/mb)
		}
	}
}
