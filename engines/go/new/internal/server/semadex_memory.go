// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"fmt"
	"os"
	"runtime"
	"runtime/debug"
	"runtime/metrics"
	"strconv"
	"strings"
)

// Memory is worth more than speed here: the engine shares a small machine with an agent.
// The limit is not a hard one: above it, the garbage collector works harder.
const (
	gcPercent   = 50
	memoryLimit = 1600 << 20
)

// machineMemory returns how much memory the machine has, or the container, or 0 if that is unknown.
func machineMemory() int64 {
	if runtime.GOOS == "darwin" {
		return 8 << 30 // none has less any more
	}
	info, err := os.ReadFile("/proc/meminfo")
	if err != nil {
		return 0
	}
	var kb int64
	if _, err := fmt.Sscanf(string(info), "MemTotal: %d kB", &kb); err != nil {
		return 0
	}
	total := kb << 10
	// The groups around ours can have a limit too. Older systems have a tree of groups for memory alone.
	groups, _ := os.ReadFile("/proc/self/cgroup")
	for line := range strings.Lines(string(groups)) {
		kind, group, _ := strings.Cut(strings.TrimPrefix(strings.TrimLeft(line, "0123456789"), ":"), ":")
		group = strings.TrimSpace(group)
		root, file := "/sys/fs/cgroup", "/memory.max"
		if kind == "memory" {
			root, file = "/sys/fs/cgroup/memory", "/memory.limit_in_bytes"
		} else if kind != "" {
			continue
		}
		for {
			text, _ := os.ReadFile(root + group + file)
			if n, err := strconv.ParseInt(strings.TrimSpace(string(text)), 10, 64); err == nil {
				total = min(total, n)
			}
			i := strings.LastIndexByte(group, '/')
			if i < 0 {
				break
			}
			group = group[:i]
		}
	}
	return total
}

func init() {
	machine := machineMemory()
	// With so much memory a check may use some more of it, which saves an eighth of the time.
	if machine > 7<<30 {
		debug.SetGCPercent(2 * gcPercent)
	} else {
		debug.SetGCPercent(gcPercent)
	}
	if os.Getenv("GOMEMLIMIT") == "" {
		debug.SetMemoryLimit(memoryLimit)
		limitAfterGC(machine)
	}
}

// limitFor returns the limit for a heap of which so much is in use. A limit close to that would have
// the garbage collector run without end: half of the time went there in a check of Telegraf.
func limitFor(live, machine int64) int64 {
	return max(memoryLimit, min(live+live/2+200<<20, machine/10*6))
}

// liveHeap returns how much memory was in use after the last garbage collection.
func liveHeap() int64 {
	live := []metrics.Sample{{Name: "/gc/heap/live:bytes"}}
	metrics.Read(live)
	if live[0].Value.Kind() != metrics.KindUint64 {
		return 0
	}
	return int64(live[0].Value.Uint64())
}

// limitAfterGC sets the limit anew after each garbage collection.
func limitAfterGC(machine int64) {
	type sentinel struct{ _ *int } // with a pointer, so that it is not put together with others
	limit := int64(memoryLimit)
	var again func(*sentinel)
	again = func(*sentinel) {
		// Setting it stops the program for a moment, so not for a small change.
		if to := limitFor(liveHeap(), machine); max(to-limit, limit-to) > 50<<20 {
			limit = to
			debug.SetMemoryLimit(limit)
		}
		runtime.SetFinalizer(new(sentinel), again)
	}
	runtime.SetFinalizer(new(sentinel), again)
}
