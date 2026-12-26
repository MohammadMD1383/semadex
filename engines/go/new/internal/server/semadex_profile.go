// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"cmp"
	"compress/gzip"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

const (
	profileUsage   = "use [--seconds N] PACKAGE [ARGS..] for a program, test [PACKAGE] [GO-TEST-ARGS] for tests, such as `test ./store -bench Get`, or the address of a running one that serves net/http/pprof"
	profileShown   = 20
	profileKept    = 200
	profileFew     = 50
	profileLimit   = 540 // seconds, if nothing else is said
	profileWatched = 10  // of a program that runs already
	profileGrace   = 15 * time.Second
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

const (
	hookNow = `type semadexHook struct {
	F            func()
	RunOnFailure bool
}

//go:linkname semadexAddHook internal/runtime/exithook.Add
func semadexAddHook(semadexHook)

func semadexAtExit(f func()) { semadexAddHook(semadexHook{f, true}) }`
	hookBefore = `//go:linkname semadexAddHook runtime.addExitHook
func semadexAddHook(f func(), runOnNonZeroExit bool)

func semadexAtExit(f func()) { semadexAddHook(f, true) }`
)

type profileFrame struct {
	name string
	file string
	from int // line of the function
	line int
}

type profileSample struct {
	value int64
	stack []profileFrame // the innermost first
}

type profileRun struct {
	cpu, mem, mutex []profileSample
	output          []byte
	code            int
	stopped         bool
	took            time.Duration
	notes           []string
}

// profileTask runs a program or tests, and tells which functions and lines take the time.
func (s *server) profileTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	seconds := 0
	if len(args) > 0 {
		v, ok := strings.CutPrefix(args[0], "--seconds")
		if ok && v == "" && len(args) > 1 {
			v, args = "="+args[1], args[1:]
		}
		if ok {
			n, err := strconv.Atoi(strings.TrimPrefix(v, "="))
			if err != nil || n <= 0 {
				return nil, errors.New(profileUsage)
			}
			seconds, args = n, args[1:]
		}
	}
	if len(args) > 0 && args[0] == "--" {
		args = args[1:]
	}
	if len(args) == 0 {
		return nil, errors.New(profileUsage)
	}
	if _, err := strconv.Atoi(args[0]); err == nil {
		return nil, errors.New("a running Go program can only be watched if it serves net/http/pprof; give the address, such as http://localhost:6060")
	}
	dir, err := os.MkdirTemp("", "semadex-profile-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)

	limit := time.Duration(cmp.Or(seconds, profileLimit)) * time.Second
	var run *profileRun
	isTest := func(a string) bool {
		name, _, _ := strings.Cut(strings.TrimLeft(a, "-"), "=")
		return strings.HasPrefix(a, "-") && (name == "bench" || name == "run" || name == "test.bench" || name == "test.run")
	}
	switch {
	case strings.HasPrefix(args[0], "http://") || strings.HasPrefix(args[0], "https://"):
		run, err = profileServer(ctx, args[0], cmp.Or(seconds, profileWatched))
	case args[0] == "test":
		run, err = profileTests(ctx, cwd, dir, args[1:], limit)
	case slices.ContainsFunc(args, isTest):
		run, err = profileTests(ctx, cwd, dir, args, limit)
	default:
		if args[0] == "run" && len(args) > 1 {
			args = args[1:]
		}
		run, err = profileProgram(ctx, cwd, dir, args, limit)
	}
	if err != nil {
		return nil, err
	}
	var roots []string
	for _, v := range s.usualViews() {
		roots = append(roots, v.Root().Path())
	}
	if len(roots) == 0 { // asked before the project was loaded
		out, err := exec.CommandContext(ctx, "go", "env", "-C", cwd, "GOWORK", "GOMOD").Output()
		if err != nil {
			return nil, err
		}
		for file := range strings.Lines(string(out)) {
			if file = strings.TrimSpace(file); file != "" && file != "off" && file != os.DevNull {
				roots = append(roots, filepath.Dir(file))
				break
			}
		}
	}
	return run.told(roots, run.took.Seconds(), seconds > 0), nil
}

// execute runs a command until it ends or its time is over.
func (r *profileRun) execute(ctx context.Context, cmd *exec.Cmd, limit time.Duration, ask syscall.Signal) error {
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

// read adds the profiles that a program has written.
func (r *profileRun) read(dir string) error {
	for _, f := range []struct {
		name, kind string
		to         *[]profileSample
	}{{"cpu", "cpu", &r.cpu}, {"mem", "alloc_space", &r.mem}, {"mutex", "delay", &r.mutex}} {
		data, err := os.ReadFile(filepath.Join(dir, f.name))
		if errors.Is(err, os.ErrNotExist) || err == nil && len(data) == 0 {
			continue
		}
		if err == nil {
			err = readPprof(data, f.kind, f.to)
		}
		if err != nil {
			return fmt.Errorf("the %s profile could not be read: %w", f.name, err)
		}
	}
	return nil
}

var (
	valueFlags = strings.Fields("C asmflags buildmode compiler gccgoflags gcflags installsuffix ldflags mod modfile overlay p pgo pkgdir tags toolexec")
	benchmark  = regexp.MustCompile(`(?m)^Benchmark\S+\s+\d+\s.*$`)
)

func profileProgram(ctx context.Context, cwd, dir string, args []string, limit time.Duration) (*profileRun, error) {
	var flags []string
	ldflags := "-checklinkname=0"
	for len(args) > 0 && strings.HasPrefix(args[0], "-") {
		name, value, has := strings.Cut(strings.TrimLeft(args[0], "-"), "=")
		flag := args[:1]
		if !has && slices.Contains(valueFlags, name) && len(args) > 1 {
			value, flag = args[1], args[:2]
		}
		switch name {
		case "ldflags":
			ldflags += " " + value
		case "overlay":
			return nil, errors.New("-overlay is in use here, to add what writes the profile")
		default:
			flags = append(flags, flag...)
		}
		args = args[len(flag):]
	}
	if len(args) == 0 {
		return nil, errors.New(profileUsage)
	}
	what := args[:1]
	for len(args) > len(what) && strings.HasSuffix(args[len(what)-1], ".go") && strings.HasSuffix(args[len(what)], ".go") {
		what = args[:len(what)+1]
	}
	args = args[len(what):]
	if len(args) > 0 && args[0] == "--" {
		args = args[1:]
	}
	goCommand := func(args ...string) (string, error) {
		cmd := exec.CommandContext(ctx, "go", args...)
		cmd.Dir = cwd
		var problems bytes.Buffer
		cmd.Stderr = &problems
		out, err := cmd.Output()
		if err != nil {
			return "", errors.New(cmp.Or(strings.TrimSpace(problems.String()), err.Error()))
		}
		return strings.TrimSpace(string(out)), nil
	}
	list, err := goCommand(append(append([]string{"list", "-f", "{{.Name}}\t{{.Dir}}"}, flags...), what...)...)
	if err != nil {
		if info, statErr := os.Stat(filepath.Join(cwd, what[0])); statErr == nil && !info.IsDir() && !strings.HasSuffix(what[0], ".go") {
			return nil, fmt.Errorf("%s is built already; give its package instead, which is built again with what writes a profile", what[0])
		}
		return nil, err
	}
	if strings.Contains(list, "\n") {
		return nil, errors.New("only one program can be measured at a time")
	}
	name, where, _ := strings.Cut(list, "\t")
	if name != "main" {
		return nil, fmt.Errorf("%s is no program; `test %s -bench .` measures its benchmarks, `test %s` its tests", what[0], what[0], what[0])
	}
	version, err := goCommand("env", "GOVERSION")
	if err != nil {
		return nil, err
	}
	hook := hookNow
	if m := regexp.MustCompile(`^go1\.(\d+)`).FindStringSubmatch(version); m != nil {
		if n, _ := strconv.Atoi(m[1]); n < 20 {
			return nil, fmt.Errorf("programs can be measured from Go 1.20 on, and this project uses %s", version)
		} else if n < 23 {
			hook, ldflags = hookBefore, strings.TrimPrefix(ldflags, "-checklinkname=0")
		}
	}
	added := filepath.Join(dir, "added.go")
	if err := os.WriteFile(added, fmt.Appendf(nil, profiled, hook), 0o644); err != nil {
		return nil, err
	}
	const file = "a_semadex_profile.go"
	overlay, err := json.Marshal(map[string]any{"Replace": map[string]string{filepath.Join(where, file): added}})
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(filepath.Join(dir, "overlay.json"), overlay, 0o644); err != nil {
		return nil, err
	}
	if strings.HasSuffix(what[0], ".go") {
		what = append(slices.Clone(what), filepath.Join(filepath.Dir(what[0]), file)) // spelled like the others
	}
	program := filepath.Join(dir, "bin", filepath.Base(where)) // as `go build` calls it
	build := append([]string{"build", "-trimpath=false", "-overlay", filepath.Join(dir, "overlay.json"), "-ldflags", strings.TrimSpace(ldflags), "-o", program}, flags...)
	if _, err := goCommand(append(build, what...)...); err != nil {
		return nil, fmt.Errorf("it could not be built:\n%w", err)
	}
	r := &profileRun{}
	cmd := exec.Command(program, args...)
	cmd.Dir, cmd.Env = cwd, append(os.Environ(), "SEMADEX_PROFILE="+dir)
	if err := r.execute(ctx, cmd, limit, syscall.SIGUSR2); err != nil {
		return nil, err
	}
	if info, err := os.Stat(filepath.Join(dir, "cpu")); err != nil || info.Size() == 0 {
		return nil, fmt.Errorf("the program ended before it could write what it did, as after a panic:\n%s", strings.Join(lastLines(r.output, 12), "\n"))
	}
	return r, r.read(dir)
}

func profileTests(ctx context.Context, cwd, dir string, args []string, limit time.Duration) (*profileRun, error) {
	var what, flags []string
	for i, a := range args {
		if strings.HasPrefix(a, "-") {
			flags = args[i:]
			break
		}
		what = append(what, a)
	}
	// Packages may also stand behind the flags.
	flags = slices.Clone(flags)
	for len(what) == 0 && len(flags) > 0 && regexp.MustCompile(`^\.{1,2}(/|$)`).MatchString(flags[len(flags)-1]) {
		what, flags = append(what, flags[len(flags)-1]), flags[:len(flags)-1]
	}
	if len(what) == 0 {
		what = []string{"."}
	}
	has := func(name string) bool {
		return slices.ContainsFunc(flags, func(a string) bool {
			a, _, _ = strings.Cut(strings.TrimLeft(a, "-"), "=")
			return a == name
		})
	}
	if has("bench") && !has("run") {
		flags = append([]string{"-run=^$"}, flags...)
	}
	list := exec.CommandContext(ctx, "go", append([]string{"list", "-f", "{{if or .TestGoFiles .XTestGoFiles}}{{.ImportPath}}{{end}}"}, what...)...)
	list.Dir = cwd
	out, err := list.Output()
	if e, ok := err.(*exec.ExitError); ok {
		return nil, errors.New(strings.TrimSpace(string(e.Stderr)))
	} else if err != nil {
		return nil, err
	}
	packages := strings.Fields(string(out))
	if len(packages) == 0 {
		return nil, fmt.Errorf("there are no tests in %s", strings.Join(what, " "))
	}
	r := &profileRun{}
	end := time.Now().Add(limit)
	for i, p := range packages {
		to := filepath.Join(dir, strconv.Itoa(i))
		if err := os.Mkdir(to, 0o755); err != nil {
			return nil, err
		}
		file := func(name string) string { return filepath.Join(to, name) }
		left := time.Until(end)
		if left <= 0 {
			r.stopped = true
			break
		}
		words := append([]string{"test", "-count=1", "-trimpath=false", "-o", file("test"), "-cpuprofile", file("cpu"), "-memprofile", file("mem"), "-mutexprofile", file("mutex")}, flags...)
		if !has("timeout") {
			// Tests end themselves then, but without a profile.
			words = slices.Insert(words, 1, "-timeout=0")
		}
		cmd := exec.Command("go", append(words[:len(words)-len(flags)], append(slices.Clone(flags), p)...)...)
		if i := slices.Index(flags, "-args"); i >= 0 {
			cmd = exec.Command("go", append(append(slices.Clone(words[:len(words)-len(flags)]), append(slices.Clone(flags[:i]), p)...), flags[i:]...)...)
		}
		cmd.Dir = cwd
		if err := r.execute(ctx, cmd, left, syscall.SIGINT); err != nil {
			return nil, err
		}
		if err := r.read(to); err != nil && !r.stopped {
			return nil, err
		}
		os.RemoveAll(to)
	}
	for _, b := range benchmark.FindAll(r.output, 40) {
		r.notes = append(r.notes, string(bytes.TrimSpace(b)))
	}
	if len(r.cpu) == 0 && (r.code != 0 || r.stopped) {
		return nil, fmt.Errorf("the tests left no profile:\n%s", strings.Join(lastLines(r.output, 12), "\n"))
	}
	return r, nil
}

// profileServer watches a program that serves net/http/pprof.
func profileServer(ctx context.Context, address string, seconds int) (*profileRun, error) {
	u, err := url.Parse(address)
	if err != nil {
		return nil, err
	}
	if !strings.Contains(u.Path, "/pprof") {
		u.Path = path.Join("/", u.Path, "debug/pprof")
	}
	u.RawQuery = ""
	r := &profileRun{took: time.Duration(seconds) * time.Second}
	for _, f := range []struct {
		name, kind string
		to         *[]profileSample
	}{{"profile", "cpu", &r.cpu}, {"allocs", "alloc_space", &r.mem}, {"mutex", "delay", &r.mutex}} {
		at := *u
		at.Path = strings.TrimSuffix(u.Path, "/") + "/" + f.name
		if f.name == "profile" {
			at.RawQuery = "seconds=" + strconv.Itoa(seconds)
		}
		request, err := http.NewRequestWithContext(ctx, "GET", at.String(), nil)
		if err != nil {
			return nil, err
		}
		answer, err := http.DefaultClient.Do(request)
		if err != nil {
			return nil, err
		}
		data, err := io.ReadAll(io.LimitReader(answer.Body, 1<<28))
		answer.Body.Close()
		switch {
		case err != nil:
			return nil, err
		case answer.StatusCode != http.StatusOK:
			if f.name != "profile" {
				continue
			}
			return nil, fmt.Errorf("%s answers %s; does the program import net/http/pprof?", at.String(), answer.Status)
		}
		if err := readPprof(data, f.kind, f.to); err != nil {
			return nil, fmt.Errorf("%s gives no profile: %w", at.String(), err)
		}
	}
	r.notes = append(r.notes, "New objects and locks are counted since the program started.")
	return r, nil
}

// readPprof reads what runtime/pprof writes: https://github.com/google/pprof/blob/main/proto/profile.proto
func readPprof(data []byte, kind string, to *[]profileSample) error {
	if len(data) > 1 && data[0] == 0x1f && data[1] == 0x8b {
		z, err := gzip.NewReader(bytes.NewReader(data))
		if err != nil {
			return err
		}
		if data, err = io.ReadAll(z); err != nil {
			return err
		}
	}
	type line struct{ function, line uint64 }
	type function struct {
		name, file uint64
		start      uint64
	}
	var (
		texts     []string
		kinds     []uint64
		samples   [][2][]uint64
		locations = make(map[uint64][]line)
		functions = make(map[uint64]function)
	)
	err := protoFields(data, func(n int, v uint64, b []byte) error {
		switch n {
		case 1: // sample_type
			return protoFields(b, func(n int, v uint64, _ []byte) error {
				if n == 1 {
					kinds = append(kinds, v)
				}
				return nil
			})
		case 2:
			var s [2][]uint64
			samples = append(samples, s)
			at := &samples[len(samples)-1]
			return protoFields(b, func(n int, v uint64, b []byte) error {
				if n != 1 && n != 2 {
					return nil
				}
				if b == nil {
					at[n-1] = append(at[n-1], v)
				}
				for len(b) > 0 {
					v, k := binary.Uvarint(b)
					if k <= 0 {
						return io.ErrUnexpectedEOF
					}
					at[n-1], b = append(at[n-1], v), b[k:]
				}
				return nil
			})
		case 4:
			var id uint64
			var lines []line
			err := protoFields(b, func(n int, v uint64, b []byte) error {
				switch n {
				case 1:
					id = v
				case 4:
					var l line
					err := protoFields(b, func(n int, v uint64, _ []byte) error {
						switch n {
						case 1:
							l.function = v
						case 2:
							l.line = v
						}
						return nil
					})
					lines = append(lines, l)
					return err
				}
				return nil
			})
			locations[id] = lines
			return err
		case 5:
			var id uint64
			var f function
			err := protoFields(b, func(n int, v uint64, _ []byte) error {
				switch n {
				case 1:
					id = v
				case 2:
					f.name = v
				case 4:
					f.file = v
				case 5:
					f.start = v
				}
				return nil
			})
			functions[id] = f
			return err
		case 6:
			texts = append(texts, string(b))
		}
		return nil
	})
	if err != nil {
		return err
	}
	text := func(i uint64) string {
		if i < uint64(len(texts)) {
			return texts[i]
		}
		return ""
	}
	column := slices.IndexFunc(kinds, func(k uint64) bool { return text(k) == kind })
	if column < 0 {
		return fmt.Errorf("it has no %s", kind)
	}
	for _, s := range samples {
		if column >= len(s[1]) || int64(s[1][column]) <= 0 {
			continue
		}
		sample := profileSample{value: int64(s[1][column])}
		for _, id := range s[0] {
			for _, l := range locations[id] {
				f := functions[l.function]
				sample.stack = append(sample.stack, profileFrame{text(f.name), text(f.file), int(f.start), int(l.line)})
			}
		}
		*to = append(*to, sample)
	}
	return nil
}

// protoFields calls do for each field of a message, with its number or its bytes.
func protoFields(b []byte, do func(n int, v uint64, b []byte) error) error {
	for len(b) > 0 {
		tag, k := binary.Uvarint(b)
		if k <= 0 {
			return io.ErrUnexpectedEOF
		}
		b = b[k:]
		var v uint64
		var inner []byte
		switch tag & 7 {
		case 0:
			if v, k = binary.Uvarint(b); k <= 0 {
				return io.ErrUnexpectedEOF
			}
			b = b[k:]
		case 1, 5:
			k = 8
			if tag&7 == 5 {
				k = 4
			}
			if len(b) < k {
				return io.ErrUnexpectedEOF
			}
			b = b[k:]
			continue
		case 2:
			if v, k = binary.Uvarint(b); k <= 0 || v > uint64(len(b)-k) {
				return io.ErrUnexpectedEOF
			}
			inner = b[k : k+int(v) : k+int(v)]
			b = b[k+int(v):]
		default:
			return errors.New("not a profile")
		}
		if err := do(int(tag>>3), v, inner); err != nil {
			return err
		}
	}
	return nil
}

type profileFunction struct {
	name, file string
	line       int
}

type profileShares struct {
	total     int64
	functions map[profileFunction]*[2]int64 // by itself, with what it calls
	lines     map[profileFunction]int64     // of the project; named after the function
}

func sharesOf(samples []profileSample, own func(string) bool) profileShares {
	all := profileShares{functions: make(map[profileFunction]*[2]int64), lines: make(map[profileFunction]int64)}
	for _, s := range samples {
		all.total += s.value
		met := make(map[profileFunction]bool)
		first := true
		for i, f := range s.stack {
			fn := profileFunction{name: shortName(f.name)}
			if own(f.file) {
				fn.file, fn.line = f.file, f.from
				if first && f.line > 0 {
					all.lines[profileFunction{fn.name, f.file, f.line}] += s.value
					first = false
				}
			}
			n := all.functions[fn]
			if n == nil {
				n = new([2]int64)
				all.functions[fn] = n
			}
			if i == 0 {
				n[0] += s.value
			}
			if !met[fn] { // one that calls itself counts once
				met[fn] = true
				n[1] += s.value
			}
		}
	}
	return all
}

// shortName leaves the folders of a package out: example.com/shop/cart.(*Cart).Total is cart.(*Cart).Total.
func shortName(name string) string {
	args := strings.IndexByte(name, '[') // type arguments may have paths too
	if args < 0 {
		args = len(name)
	}
	name = name[strings.LastIndexByte(name[:args], '/')+1:]
	if from := strings.Index(name, "[go.shape."); from >= 0 { // what the compiler shares code for
		depth := 0
		for i, c := range name[from:] {
			switch c {
			case '[':
				depth++
			case ']':
				depth--
			}
			if depth == 0 {
				return name[:from] + "[...]" + name[from+i+1:]
			}
		}
	}
	return name
}

type profileEntry struct {
	Name    string `json:"name"`
	File    string `json:"file"`
	Line    int    `json:"line"`
	Own     int64  `json:"own"`
	Samples int64  `json:"samples"`
}

type profileLineEntry struct {
	File string `json:"file"`
	Line int    `json:"line"`
	N    int64  `json:"n"`
	In   string `json:"in"`
}

func (r *profileRun) told(roots []string, took float64, asked bool) *taskAnswer {
	own := func(file string) bool {
		return slices.ContainsFunc(roots, func(root string) bool {
			rel, ok := strings.CutPrefix(file, root+string(filepath.Separator))
			return ok && !strings.HasPrefix(rel, "vendor/") && !strings.Contains(rel, "/vendor/") && filepath.Base(rel) != "a_semadex_profile.go"
		})
	}
	shown := func(file string) string {
		for _, root := range roots {
			if rel, ok := strings.CutPrefix(file, root+string(filepath.Separator)); ok {
				if root != roots[0] {
					return relative(roots[0], file)
				}
				return rel
			}
		}
		return ""
	}
	work, memory, wait := sharesOf(r.cpu, own), sharesOf(r.mem, own), sharesOf(r.mutex, own)
	const tick = 10 * time.Millisecond // so often a sample is taken
	count := work.total / int64(tick)
	share := func(n, all int64) string {
		return fmt.Sprintf("%5.1f%%", float64(n)*100/math.Max(float64(all), 1))
	}
	order := func(by int) []profileEntry {
		var list []profileEntry
		for f, n := range work.functions {
			list = append(list, profileEntry{f.name, shown(f.file), f.line, n[0] / int64(tick), n[1] / int64(tick)})
		}
		slices.SortFunc(list, func(a, b profileEntry) int {
			x, y := a.Own, b.Own
			if by == 1 {
				x, y = a.Samples, b.Samples
			}
			return cmp.Or(cmp.Compare(y, x), cmp.Compare(a.Name, b.Name), cmp.Compare(a.File, b.File), a.Line-b.Line)
		})
		return list
	}
	var text strings.Builder
	fmt.Fprintf(&text, "%d samples of running code in %.1f s, %.2f s of processor time\n", count, took, time.Duration(work.total).Seconds())
	if count < profileFew {
		text.WriteString("So few samples tell little: run it longer, or with more to do.\n")
	}
	for _, n := range r.notes {
		text.WriteString(n + "\n")
	}
	functions := func(title string, list []profileEntry, of func(profileEntry) int64, keep func(profileEntry) bool) {
		n := 0
		for _, f := range list {
			if v := of(f); v*200 <= count || !keep(f) {
				continue
			}
			if n == 0 {
				text.WriteString("\n" + title + "\n")
			}
			if n++; n > profileShown {
				break
			}
			place := ""
			if f.File != "" {
				place = fmt.Sprintf("  %s:%d", f.File, f.Line)
			}
			fmt.Fprintf(&text, "%s  %s%s\n", share(of(f), count), f.Name, place)
		}
	}
	top := func(s profileShares, unit int64) []profileLineEntry {
		list := []profileLineEntry{}
		for _, f := range slices.Collect(maps.Keys(s.lines)) {
			if n := s.lines[f]; n*200 > s.total {
				list = append(list, profileLineEntry{shown(f.file), f.line, n / unit, f.name})
			}
		}
		slices.SortFunc(list, func(a, b profileLineEntry) int {
			return cmp.Or(cmp.Compare(b.N, a.N), cmp.Compare(a.File, b.File), a.Line-b.Line, cmp.Compare(a.In, b.In))
		})
		return list[:min(len(list), profileKept)]
	}
	lines := func(title string, list []profileLineEntry, total int64, most int) {
		for i, l := range list[:min(len(list), most)] {
			if i == 0 {
				text.WriteString("\n" + title + "\n")
			}
			fmt.Fprintf(&text, "%s  %s:%d  in %s\n", share(l.N, total), l.File, l.Line, l.In)
		}
	}
	byOwn := order(0)
	ofWork, ofMemory, ofWait := top(work, int64(tick)), top(memory, 1), top(wait, 1)
	functions("Functions of the project, with what they call:", order(1), func(f profileEntry) int64 { return f.Samples }, func(f profileEntry) bool { return f.File != "" })
	lines("Lines of the project, with the library code they call:", ofWork, count, profileShown)
	functions("All functions, without what they call:", byOwn, func(f profileEntry) int64 { return f.Own }, func(profileEntry) bool { return true })
	lines(fmt.Sprintf("Lines that make new objects, about %d MB in all:", (memory.total+1<<20-1)>>20), ofMemory, memory.total, profileShown/2)
	lines(fmt.Sprintf("Lines that let others wait for a lock, %.2f s in all:", time.Duration(wait.total).Seconds()), ofWait, wait.total, profileShown/2)
	ok := r.stopped && asked || r.code == 0
	if r.stopped && !asked {
		text.WriteString("\nIt was stopped; `--seconds N` in front says after how long.\n")
	} else if !ok {
		fmt.Fprintf(&text, "\nIt ended with code %d:\n%s\n", r.code, strings.Join(lastLines(r.output, 10), "\n"))
	}
	return &taskAnswer{ok, text.String(), map[string]any{
		"samples": count, "seconds": math.Round(took*10) / 10, "code": r.code, "functions": byOwn[:min(len(byOwn), profileKept)],
		"lines": ofWork, "new_bytes": ofMemory, "waits_ns": ofWait,
	}}
}
