// Part of semadex, not of gopls. See engines/go/README.md.

//go:build windows

package server

import (
	"syscall"
	"unsafe"
)

type memoryStatusEx struct {
	length               uint32
	memoryLoad           uint32
	totalPhys            uint64
	availPhys            uint64
	totalPageFile        uint64
	availPageFile        uint64
	totalVirtual         uint64
	availVirtual         uint64
	availExtendedVirtual uint64
}

var procGlobalMemoryStatusEx = syscall.NewLazyDLL("kernel32.dll").NewProc("GlobalMemoryStatusEx")

// machineMemory returns how much physical memory the Windows machine has, or 0 if unavailable.
func machineMemory() int64 {
	var status memoryStatusEx
	status.length = uint32(unsafe.Sizeof(status))
	r, _, _ := procGlobalMemoryStatusEx.Call(uintptr(unsafe.Pointer(&status)))
	if r == 0 {
		return 0
	}
	return int64(status.totalPhys)
}
