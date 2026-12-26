package main

import (
	"bytes"
	"context"
	"debug/buildinfo"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
)

// The arguments of a launch request, from plugin.toml.
type request struct {
	Command []string          `json:"command"`
	Cwd     string            `json:"cwd"`
	Env     map[string]string `json:"env"`
}

// launch builds what the command would run, and returns the launch arguments for Delve.
func launch(ctx context.Context, dir string, arguments []byte) (map[string]any, error) {
	var r request
	if err := json.Unmarshal(arguments, &r); err != nil {
		return nil, err
	}
	if len(r.Command) == 0 {
		return nil, errors.New("no command to debug")
	}
	for k, v := range r.Env {
		os.Setenv(k, v)
	}
	if err := os.Chdir(r.Cwd); err != nil {
		return nil, err
	}
	b := &build{ctx: ctx, out: filepath.Join(dir, "program"), cwd: r.Cwd}
	name, args := filepath.Base(r.Command[0]), r.Command[1:]
	var err error
	switch {
	case strings.TrimSuffix(name, ".exe") == "dlv":
		return b.core(args)
	case strings.TrimSuffix(name, ".exe") != "go":
		err = b.program(r.Command[0], args)
	case len(args) > 0 && args[0] == "test":
		err = b.test(args[1:])
	case len(args) > 0 && args[0] == "run":
		err = b.run(args[1:])
	default:
		err = errors.New("of the go command, `go test` and `go run` can be debugged")
	}
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"mode": "exec", "program": b.out, "args": b.args, "cwd": b.cwd, "substitutePath": b.sources,
		"outputMode": "remote", "hideSystemGoroutines": true, "stackTraceDepth": 200,
	}, nil
}

// core looks into the memory that a program left when it crashed. The command is the one of Delve, which
// need not be installed.
func (b *build) core(args []string) (map[string]any, error) {
	if len(args) != 3 || args[0] != "core" {
		return nil, errors.New("write `dlv core PROGRAM CORE_FILE` to look at a crash; others are debugged as `go test`, `go run` or the program itself")
	}
	if err := b.program(args[1], nil); err != nil {
		return nil, err
	}
	file, err := filepath.Abs(args[2])
	if err != nil {
		return nil, err
	}
	if _, err := os.Stat(file); err != nil {
		return nil, err
	}
	return map[string]any{
		"mode": "core", "program": b.out, "coreFilePath": file, "cwd": b.cwd, "substitutePath": b.sources,
		"stopOnEntry": true, "hideSystemGoroutines": true, "stackTraceDepth": 200,
	}, nil
}

// attach returns the attach arguments for Delve, for a process that runs already.
func attach(ctx context.Context, arguments []byte) (map[string]any, error) {
	var r struct {
		Pid int    `json:"pid"`
		Cwd string `json:"cwd"`
	}
	if err := json.Unmarshal(arguments, &r); err != nil {
		return nil, err
	}
	if err := os.Chdir(r.Cwd); err != nil {
		return nil, err
	}
	config := map[string]any{
		"mode": "local", "processId": r.Pid, "hideSystemGoroutines": true, "stackTraceDepth": 200,
	}
	path, err := programOf(ctx, r.Pid)
	if err != nil {
		return nil, err
	}
	b := &build{ctx: ctx, cwd: r.Cwd}
	if err := b.inspect(path, fmt.Sprintf("process %d", r.Pid)); err != nil {
		return nil, err
	}
	config["substitutePath"] = b.sources
	return config, nil
}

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

// A build turns a command into a program for Delve.
type build struct {
	ctx  context.Context
	out  string   // the program
	args []string // its arguments
	cwd  string
	// Where its sources are, if it was built with -trimpath.
	sources []map[string]string
}

// program takes one that is built already.
func (b *build) program(name string, args []string) error {
	path, err := exec.LookPath(name)
	if err != nil && !errors.Is(err, exec.ErrDot) {
		return err
	}
	if path, err = filepath.Abs(path); err != nil {
		return err
	}
	b.out, b.args = path, args
	return b.inspect(path, "`"+name+"`")
}

// inspect refuses what can't be debugged, and finds the sources.
func (b *build) inspect(path, name string) error {
	info, err := buildinfo.ReadFile(path)
	if err != nil {
		return fmt.Errorf("%s is not a Go program; debug `go test`, `go run` or a program that go built", name)
	}
	for _, s := range info.Settings {
		switch {
		case s.Key == "-ldflags" && regexp.MustCompile(`(^|[\s'"])-[sw]\b`).MatchString(s.Value):
			return fmt.Errorf("%s was built without debug information (-ldflags=%s); build it without, or use `go run`", name, s.Value)
		case s.Key == "-trimpath" && s.Value == "true":
			b.sources = b.modules()
		}
	}
	return nil
}

// modules says where the modules of this project are. A program built with -trimpath knows its files
// by the path of their module.
func (b *build) modules() []map[string]string {
	list := exec.CommandContext(b.ctx, "go", "list", "-m", "-f", "{{if .Main}}{{.Path}}\t{{.Dir}}{{end}}")
	list.Dir = b.cwd
	out, _ := list.Output()
	var all []map[string]string
	for line := range strings.Lines(string(out)) {
		if path, dir, ok := strings.Cut(strings.TrimSpace(line), "\t"); ok {
			all = append(all, map[string]string{"from": dir, "to": path})
		}
	}
	return all
}

// Flags that take a value in the next argument, if not after `=`.
var (
	buildValues  = strings.Fields("C p covermode coverpkg asmflags buildmode compiler gccgoflags gcflags installsuffix ldflags mod modfile overlay pgo pkgdir tags toolexec exec o")
	testValues   = strings.Fields("bench benchtime blockprofile blockprofilerate count coverprofile cpu cpuprofile fuzz fuzzcachedir fuzzminimizetime fuzztime list memprofile memprofilerate mutexprofile mutexprofilefraction outputdir parallel run shuffle skip timeout trace")
	testSwitches = strings.Fields("artifacts benchmem failfast fullpath short v")
	// Of no use here, or in the way.
	dropped = strings.Fields("c cover coverpkg covermode coverprofile exec i json n o timeout trimpath vet")
)

// flag splits off the first argument, a flag, with its value.
func flag(args []string) (name, value string, whole, rest []string) {
	name, value, has := strings.Cut(strings.TrimPrefix(strings.TrimPrefix(args[0], "-"), "-"), "=")
	n := 1
	name = strings.TrimPrefix(name, "test.")
	if !has && len(args) > 1 && (slices.Contains(buildValues, name) || slices.Contains(testValues, name) || name == "vet") {
		value, n = args[1], 2
	}
	return name, value, args[:n], args[n:]
}

// run is `go run [build flags] package [arguments]`.
func (b *build) run(args []string) error {
	var flags, what []string
	for len(args) > 0 && strings.HasPrefix(args[0], "-") {
		name, _, whole, rest := flag(args)
		if !slices.Contains(dropped, name) {
			flags = append(flags, whole...)
		}
		args = rest
	}
	for len(args) > 0 && strings.HasSuffix(args[0], ".go") {
		what, args = append(what, args[0]), args[1:]
	}
	if len(what) == 0 {
		if len(args) == 0 {
			return errors.New("go run: name a package or files")
		}
		if strings.Contains(args[0], "@") {
			return fmt.Errorf("%s is not part of this project; get it and debug it there", args[0])
		}
		what, args = args[:1], args[1:]
	}
	b.args = args
	return b.compile("build", flags, what)
}

type pkg struct {
	ImportPath, Dir           string
	TestGoFiles, XTestGoFiles []string
}

// test is `go test [flags] [package] [flags] [-args ...]`.
func (b *build) test(args []string) error {
	var flags, packages []string
	run := ""
	for len(args) > 0 {
		if !strings.HasPrefix(args[0], "-") {
			packages, args = append(packages, args[0]), args[1:]
			continue
		}
		if args[0] == "-args" || args[0] == "--args" {
			b.args = append(b.args, args[1:]...)
			break
		}
		name, value, whole, rest := flag(args)
		args = rest
		switch {
		case slices.Contains(dropped, name):
		case slices.Contains(testValues, name):
			b.args = append(b.args, "-test."+name+"="+value)
			if name == "run" || name == "fuzz" || name == "bench" {
				run = value
			}
		case slices.Contains(testSwitches, name):
			b.args = append(b.args, strings.Replace(whole[0], strings.TrimLeft(whole[0], "-"), "test."+strings.TrimPrefix(strings.TrimLeft(whole[0], "-"), "test."), 1))
		case slices.Contains(buildValues, name) || slices.Contains(strings.Fields("a race msan asan v work x buildvcs linkshared modcacherw"), name):
			flags = append(flags, whole...)
		default:
			b.args = append(b.args, whole...) // the tests' own
		}
	}
	// Waiting at a breakpoint must not count.
	b.args = append([]string{"-test.timeout=0", "-test.paniconexit0"}, b.args...)
	p, err := b.choose(flags, packages, run)
	if err != nil {
		return err
	}
	b.cwd = p.Dir
	return b.compile("test", flags, []string{p.ImportPath})
}

// choose finds the one package to test. A debugger runs one program, and each package is one.
func (b *build) choose(flags, patterns []string, run string) (*pkg, error) {
	var tags []string
	for i, f := range flags {
		if name := strings.TrimLeft(f, "-"); strings.HasPrefix(name, "tags") || strings.HasPrefix(name, "mod") {
			tags = append(tags, f)
			if !strings.Contains(f, "=") && i+1 < len(flags) && name != "modcacherw" {
				tags = append(tags, flags[i+1])
			}
		}
	}
	out, err := b.goCommand(slices.Concat([]string{"list", "-json=ImportPath,Dir,TestGoFiles,XTestGoFiles"}, tags, patterns))
	if err != nil {
		return nil, err
	}
	var found []*pkg
	first, _, _ := strings.Cut(run, "/")
	wanted, err := regexp.Compile(first)
	if err != nil {
		return nil, fmt.Errorf("-run %s: %v", run, err)
	}
	all := 0
	for d := json.NewDecoder(bytes.NewReader(out)); ; {
		p := new(pkg)
		if err := d.Decode(p); err == io.EOF {
			break
		} else if err != nil {
			return nil, err
		}
		all++
		if p.has(wanted) {
			found = append(found, p)
		}
	}
	switch {
	case len(found) == 1:
		return found[0], nil
	case len(found) == 0 && run != "":
		return nil, fmt.Errorf("no test matches `%s` in %s", first, count(all))
	case len(found) == 0:
		return nil, fmt.Errorf("no tests in %s", count(all))
	}
	names := make([]string, 0, 10)
	for _, p := range found[:min(len(found), 10)] {
		names = append(names, p.ImportPath)
	}
	if len(found) > len(names) {
		names = append(names, fmt.Sprintf("%d more", len(found)-len(names)))
	}
	return nil, fmt.Errorf("only one package can be debugged at a time, and these have such tests: %s", strings.Join(names, ", "))
}

func count(packages int) string {
	if packages == 1 {
		return "this package"
	}
	return fmt.Sprintf("these %d packages", packages)
}

var testFunc = regexp.MustCompile(`(?m)^func ((?:Test|Benchmark|Fuzz|Example)\w*)\(`)

// has reports whether the package has a test with such a name.
func (p *pkg) has(name *regexp.Regexp) bool {
	for _, f := range slices.Concat(p.TestGoFiles, p.XTestGoFiles) {
		src, err := os.ReadFile(filepath.Join(p.Dir, f))
		if err != nil {
			continue
		}
		for _, m := range testFunc.FindAllSubmatch(src, -1) {
			if string(m[1]) != "TestMain" && name.Match(m[1]) {
				return true
			}
		}
	}
	return false
}

// compile builds without optimizations, which would hide variables and skip lines.
func (b *build) compile(command string, flags, what []string) error {
	args := []string{command, "-o", b.out}
	if command == "test" {
		args = append(args, "-c", "-vet=off")
	}
	args = append(args, flags...)
	args = append(args, "-gcflags=all=-N -l")
	_, err := b.goCommand(append(args, what...))
	return err
}

func (b *build) goCommand(args []string) ([]byte, error) {
	cmd := exec.CommandContext(b.ctx, "go", args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	if err := cmd.Run(); err != nil {
		if b.ctx.Err() != nil {
			return nil, errors.New("stopped while building")
		}
		if text := strings.TrimSpace(stderr.String()); text != "" {
			return nil, fmt.Errorf("go %s failed:\n%s", args[0], text)
		}
		return nil, fmt.Errorf("go %s: %v", args[0], err)
	}
	return stdout.Bytes(), nil
}
