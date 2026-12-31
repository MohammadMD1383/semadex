// Part of semadex, not of gopls. See engines/go/README.md.

//go:build windows

package server

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"
	"unsafe"

	"golang.org/x/sys/windows"
)

// profiled is a file added to a program, which writes the profiles when that ends: by itself, through
// os.Exit or when we create a stop file in SEMADEX_PROFILE. %s is how the runtime lets one know of the end.
const profiled = `package main

import (
	"os"
	"path/filepath"
	"runtime"
	"runtime/pprof"
	"sync"
	"time"
	_ "unsafe"
)

%s

func init() {
	dir := os.Getenv("SEMADEX_PROFILE")
	if dir == "" {
		return
	}
	os.Unsetenv("SEMADEX_PROFILE") // for programs that this one starts
	runtime.SetMutexProfileFraction(5)
	cpu, err := os.Create(filepath.Join(dir, "cpu"))
	if err != nil || pprof.StartCPUProfile(cpu) != nil {
		return
	}
	var once sync.Once
	end := func() {
		once.Do(func() {
			pprof.StopCPUProfile()
			cpu.Close()
			for name, file := range map[string]string{"allocs": "mem", "mutex": "mutex"} {
				if f, err := os.Create(filepath.Join(dir, file)); err == nil {
					pprof.Lookup(name).WriteTo(f, 0)
					f.Close()
				}
			}
		})
	}
	semadexAtExit(end)
	stop := filepath.Join(dir, "stop")
	go func() {
		t := time.NewTicker(50 * time.Millisecond)
		defer t.Stop()
		for range t.C {
			if _, err := os.Stat(stop); err == nil {
				end()
				os.Exit(0)
			}
		}
	}()
}
`

// newProfileJob creates a Windows Job Object that terminates all processes in the tree when closed.
func newProfileJob() windows.Handle {
	job, err := windows.CreateJobObject(nil, nil)
	if err != nil {
		return 0
	}
	var info windows.JOBOBJECT_EXTENDED_LIMIT_INFORMATION
	info.BasicLimitInformation.LimitFlags = windows.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
	_, err = windows.SetInformationJobObject(
		job,
		windows.JobObjectExtendedLimitInformation,
		uintptr(unsafe.Pointer(&info)),
		uint32(unsafe.Sizeof(info)),
	)
	if err != nil {
		windows.CloseHandle(job)
		return 0
	}
	return job
}

// execute runs a command until it ends or its time is over.
func (r *profileRun) execute(ctx context.Context, cmd *exec.Cmd, limit time.Duration, stop profileStop, stopDir string) error {
	out, err := os.CreateTemp("", "semadex-output-")
	if err != nil {
		return err
	}
	outPath := out.Name()
	closed := false
	closeOut := func() {
		if !closed {
			closed = true
			out.Close()
		}
	}
	defer func() {
		closeOut()
		os.Remove(outPath)
	}()
	cmd.Stdout, cmd.Stderr = out, out
	if stop == stopTests {
		cmd.SysProcAttr = &syscall.SysProcAttr{CreationFlags: windows.CREATE_NEW_PROCESS_GROUP}
	}
	job := newProfileJob()
	if err := cmd.Start(); err != nil {
		if job != 0 {
			windows.CloseHandle(job)
		}
		return err
	}
	if job != 0 {
		if proc, err := windows.OpenProcess(windows.PROCESS_SET_QUOTA|windows.PROCESS_TERMINATE, false, uint32(cmd.Process.Pid)); err == nil {
			_ = windows.AssignProcessToJobObject(job, proc)
			windows.CloseHandle(proc)
		}
	}
	killTree := func() {
		if job != 0 {
			_ = windows.TerminateJobObject(job, 1)
		}
		_ = cmd.Process.Kill()
	}
	defer func() {
		killTree()
		if job != 0 {
			windows.CloseHandle(job)
		}
	}()
	begin := time.Now()
	defer func() { r.took += time.Since(begin) }()
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case err = <-done:
	case <-ctx.Done():
		killTree()
		<-done
		return ctx.Err()
	case <-time.After(limit):
		r.stopped = true
		if stop == stopProgram && stopDir != "" {
			_ = os.WriteFile(filepath.Join(stopDir, "stop"), nil, 0o600)
		} else {
			_ = windows.GenerateConsoleCtrlEvent(windows.CTRL_BREAK_EVENT, uint32(cmd.Process.Pid))
		}
		select {
		case err = <-done:
		case <-time.After(profileGrace):
			killTree()
			err = <-done
		}
	}
	closeOut()
	text, _ := os.ReadFile(outPath)
	r.output = append(r.output, text...)
	if _, exited := err.(*exec.ExitError); err != nil && !exited {
		return err
	}
	if c := cmd.ProcessState.ExitCode(); c != 0 {
		r.code = c
	}
	return nil
}
