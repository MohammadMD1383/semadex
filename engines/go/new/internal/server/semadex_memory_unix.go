// Part of semadex, not of gopls. See engines/go/README.md.

//go:build !windows

package server

import (
	"fmt"
	"os"
	"runtime"
	"strconv"
	"strings"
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
