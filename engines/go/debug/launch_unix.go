//go:build !windows

package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"strings"
)

// programOf finds the file that a process runs.
func programOf(ctx context.Context, pid int) (string, error) {
	path := fmt.Sprintf("/proc/%d/exe", pid)
	if runtime.GOOS == "linux" {
		if _, err := os.Stat(path); errors.Is(err, os.ErrNotExist) {
			return "", fmt.Errorf("no process %d is running", pid)
		} else if err != nil {
			return "", fmt.Errorf("process %d belongs to someone else: %w", pid, err)
		}
		return path, nil
	}
	out, err := exec.CommandContext(ctx, "ps", "-o", "comm=", "-p", fmt.Sprint(pid)).Output()
	if path = strings.TrimSpace(string(out)); err != nil || path == "" {
		return "", fmt.Errorf("no process %d is running", pid)
	}
	return exec.LookPath(path)
}
