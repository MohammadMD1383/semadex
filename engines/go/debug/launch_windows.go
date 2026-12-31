//go:build windows

package main

import (
	"context"
	"errors"
	"fmt"
	"syscall"
	"unsafe"
)

const (
	processQueryLimitedInformation = 0x1000
	errInvalidParameter            = syscall.Errno(87)
	errAccessDenied                = syscall.Errno(5)
	errInsufficientBuffer          = syscall.Errno(122)
)

var (
	kernel32                     = syscall.NewLazyDLL("kernel32.dll")
	procQueryFullProcessImageW   = kernel32.NewProc("QueryFullProcessImageNameW")
)

// programOf finds the executable path of a running Windows process.
func programOf(_ context.Context, pid int) (string, error) {
	if pid <= 0 {
		return "", fmt.Errorf("no process %d is running", pid)
	}
	h, err := syscall.OpenProcess(processQueryLimitedInformation, false, uint32(pid))
	if err != nil {
		if errors.Is(err, errInvalidParameter) {
			return "", fmt.Errorf("no process %d is running", pid)
		}
		if errors.Is(err, errAccessDenied) {
			return "", fmt.Errorf("process %d belongs to someone else: %w", pid, err)
		}
		return "", fmt.Errorf("no process %d is running: %w", pid, err)
	}
	defer syscall.CloseHandle(h)
	buf := make([]uint16, 1024)
	for {
		n := uint32(len(buf))
		r, _, callErr := procQueryFullProcessImageW.Call(
			uintptr(h),
			0,
			uintptr(unsafe.Pointer(&buf[0])),
			uintptr(unsafe.Pointer(&n)),
		)
		if r != 0 {
			return syscall.UTF16ToString(buf[:n]), nil
		}
		if errors.Is(callErr, errInsufficientBuffer) && len(buf) < 32768 {
			buf = make([]uint16, len(buf)*2)
			continue
		}
		return "", fmt.Errorf("process %d: %w", pid, callErr)
	}
}
