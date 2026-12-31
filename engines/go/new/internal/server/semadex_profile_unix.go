// Part of semadex, not of gopls. See engines/go/README.md.

//go:build unix

package server

import (
	"context"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// profiled is a file added to a program, which writes the profiles when that ends: by itself, through
// os.Exit or by our signal. %s is how the runtime lets one know of the end.
const profiled = `package main

import (
	"os"
	"os/signal"
	"runtime"
	"runtime/pprof"
	"sync"
	"syscall"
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
	cpu, err := os.Create(dir + "/cpu")
	if err != nil || pprof.StartCPUProfile(cpu) != nil {
		return
	}
	var once sync.Once
	end := func() {
		once.Do(func() {
			pprof.StopCPUProfile()
			cpu.Close()
			for name, file := range map[string]string{"allocs": "mem", "mutex": "mutex"} {
				if f, err := os.Create(dir + "/" + file); err == nil {
					pprof.Lookup(name).WriteTo(f, 0)
					f.Close()
				}
			}
		})
	}
	semadexAtExit(end)
	stop := make(chan os.Signal, 1)
	signal.Notify(stop, syscall.SIGUSR2)
	go func() {
		<-stop
		end()
		os.Exit(0)
	}()
}
`

// execute runs a command until it ends or its time is over.
func (r *profileRun) execute(ctx context.Context, cmd *exec.Cmd, limit time.Duration, stop profileStop, _ string) error {
	out, err := os.CreateTemp("", "semadex-output-")
	if err != nil {
		return err
	}
	defer os.Remove(out.Name())
	defer out.Close()
	cmd.Stdout, cmd.Stderr = out, out
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	if err := cmd.Start(); err != nil {
		return err
	}
	begin := time.Now()
	defer func() { r.took += time.Since(begin) }()
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	all := func(s syscall.Signal) { syscall.Kill(-cmd.Process.Pid, s) }
	defer all(syscall.SIGKILL) // what it started and left
	ask := syscall.SIGINT
	if stop == stopProgram {
		ask = syscall.SIGUSR2
	}
	select {
	case err = <-done:
	case <-ctx.Done():
		all(syscall.SIGKILL)
		<-done
		return ctx.Err()
	case <-time.After(limit):
		r.stopped = true
		cmd.Process.Signal(ask)
		select {
		case err = <-done:
		case <-time.After(profileGrace):
			all(syscall.SIGKILL)
			err = <-done
		}
	}
	text, _ := os.ReadFile(out.Name())
	r.output = append(r.output, text...)
	if _, exited := err.(*exec.ExitError); err != nil && !exited {
		return err
	}
	if c := cmd.ProcessState.ExitCode(); c != 0 {
		r.code = c
	}
	return nil
}
