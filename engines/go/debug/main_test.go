package main

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/google/go-dap"
)

var files = map[string]string{
	"go.mod": "module example.com/m\n\ngo 1.26\n",
	"shop/shop.go": `package shop

type Item struct {
	Name  string
	Price int
}

type Cart struct{ Items []*Item }

func (c *Cart) Total() (sum int) {
	for _, item := range c.Items {
		sum += item.Price
	}
	return sum
}

func Crash(c *Cart) int { return len(c.Items) }
`,
	"shop/shop_test.go": `package shop

import "testing"

func TestTotal(t *testing.T) {
	if n := (&Cart{[]*Item{{"tea", 3}, {"cup", 4}}}).Total(); n != 7 {
		t.Fatal(n)
	}
}

func TestCrash(t *testing.T) { Crash(nil) }
`,
	"other/other_test.go": "package other\n\nimport \"testing\"\n\nfunc TestOther(t *testing.T) {}\n",
	"server/main.go": `package main

import (
	"fmt"
	_ "net" // uses libc, where there is a C compiler
	"time"

	"example.com/m/shop"
)

func main() {
	for {
		time.Sleep(100 * time.Millisecond)
		fmt.Println((&shop.Cart{Items: []*shop.Item{{Name: "tea", Price: 3}}}).Total())
	}
}
`,
	// Linux may let a process debug only those that it started, or that allow it.
	"server/allow_linux.go": `package main

import "syscall"

func init() {
	const setPtracer, any = 0x59616d61, ^uintptr(0)
	syscall.RawSyscall(syscall.SYS_PRCTL, setPtracer, any, 0)
}
`,
	"reads/main.go": `package main

import (
	"fmt"
	"io"
	"os"
)

func main() {
	all, err := io.ReadAll(os.Stdin)
	fmt.Println(len(all), err)
}
`,
	"limits/main.go": `package main

import "fmt"

type Point struct{ X, Y int }

var kept *Point

func (p Point) Sum() int         { return p.X + p.Y }
func (p *Point) Escapes() *Point { kept = p; return p }
func never(n int) int            { return n }

func main() {
	p := Point{1, 2}
	total := p.Sum()
	fmt.Println(total, p.X)
	q := &Point{3, 4}
	fmt.Println(q.Escapes())
	fmt.Println(total)
}
`,
	"broken/main.go": "package main\n\nfunc main() { missing() }\n",
}

func project(t *testing.T) string {
	dir, err := filepath.EvalSymlinks(t.TempDir()) // the compiler writes real paths
	if err != nil {
		t.Fatal(err)
	}
	for name, text := range files {
		path := filepath.Join(dir, name)
		os.MkdirAll(filepath.Dir(path), 0o755)
		if err := os.WriteFile(path, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

func TestLaunch(t *testing.T) {
	dir := project(t)
	t.Chdir(dir) // so that it comes back
	for _, test := range []struct {
		command string
		args    []string
		refused string
	}{
		{"go test ./... -run TestTotal -v -count 1 -timeout 5s -custom", []string{"-test.timeout=0", "-test.paniconexit0", "-test.run=TestTotal", "-test.v", "-test.count=1", "-custom"}, ""},
		{"go test -test.short=false -tags x ./other -args a -v", []string{"-test.timeout=0", "-test.paniconexit0", "-test.short=false", "a", "-v"}, ""},
		{"go test ./...", nil, "only one package can be debugged at a time, and these have such tests: example.com/m/other, example.com/m/shop"},
		{"go test ./shop -run Nope", nil, "no test matches `Nope` in this package"},
		{"go run ./broken", nil, "broken/main.go:3:15: undefined: missing"},
		{"go run example.com/tool@latest", nil, "not part of this project"},
		{"go vet ./...", nil, "`go test` and `go run` can be debugged"},
		{"sh -c true", nil, "`sh` is not a Go program"},
	} {
		arguments, _ := json.Marshal(request{Command: strings.Fields(test.command), Cwd: dir})
		config, err := launch(context.Background(), t.TempDir(), arguments)
		if test.refused != "" {
			if err == nil || !strings.Contains(err.Error(), test.refused) {
				t.Errorf("%s: %v", test.command, err)
			}
			continue
		}
		if err != nil {
			t.Errorf("%s: %v", test.command, err)
		} else if args := config["args"].([]string); !slices.Equal(args, test.args) {
			t.Errorf("%s: %q", test.command, args)
		}
	}
}

// A client talks to the program as semadex does.
type client struct {
	t   *testing.T
	in  interface{ Write([]byte) (int, error) }
	out *bufio.Reader
	seq int
}

func (c *client) send(command string, arguments any) {
	c.seq++
	m, _ := json.Marshal(map[string]any{"seq": c.seq, "type": "request", "command": command, "arguments": arguments})
	if err := dap.WriteBaseMessage(c.in, m); err != nil {
		c.t.Fatal(err)
	}
}

// until reads up to an event, or the answer to a command.
func (c *client) until(name string) map[string]any {
	c.t.Helper()
	for {
		m, err := dap.ReadBaseMessage(c.out)
		if err != nil {
			c.t.Fatalf("waiting for %s: %v", name, err)
		}
		var v map[string]any
		json.Unmarshal(m, &v)
		if name == "initialized" && v["success"] == false {
			c.t.Fatalf("%v: %v", v["command"], v["message"])
		}
		if name == "stopped" && v["event"] == "terminated" {
			c.t.Fatal("the program ended before it stopped")
		}
		if v["event"] == name || v["command"] == name {
			body, _ := v["body"].(map[string]any)
			if body == nil {
				body = map[string]any{}
			}
			body["failed"] = v["message"]
			return body
		}
	}
}

func (c *client) ask(command string, arguments any) map[string]any {
	c.t.Helper()
	c.send(command, arguments)
	return c.until(command)
}

func (c *client) top(stop map[string]any) (id any, name string, line float64) {
	c.t.Helper()
	r := c.ask("stackTrace", map[string]any{"threadId": stop["threadId"], "levels": 50})
	f := r["stackFrames"].([]any)[0].(map[string]any)
	return f["id"], f["name"].(string), f["line"].(float64)
}

func start(t *testing.T, program, dir, command string, breakpoints ...any) *client {
	t.Helper()
	return begin(t, program, dir, "launch", map[string]any{"command": strings.Fields(command), "cwd": dir}, breakpoints...)
}

func begin(t *testing.T, program, dir, how string, arguments map[string]any, breakpoints ...any) *client {
	t.Helper()
	cmd := exec.Command(program)
	in, _ := cmd.StdinPipe()
	out, _ := cmd.StdoutPipe()
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		in.Close() // ends everything
		cmd.Wait()
	})
	c := &client{t: t, in: in, out: bufio.NewReader(out)}
	file := "shop/shop.go"
	if command, _ := arguments["command"].([]string); strings.Contains(strings.Join(command, " "), "limits") {
		file = "limits/main.go"
	}
	c.ask("initialize", map[string]any{"adapterID": "go", "linesStartAt1": true, "columnsStartAt1": true, "pathFormat": "path"})
	c.send(how, arguments)
	c.until("initialized")
	c.ask("setBreakpoints", map[string]any{"source": map[string]any{"path": filepath.Join(dir, file)}, "breakpoints": breakpoints})
	c.ask("setExceptionBreakpoints", map[string]any{"filters": []string{"unrecovered-panic", "runtime-fatal-throw"}})
	c.send("configurationDone", nil)
	return c
}

func TestSession(t *testing.T) {
	program := filepath.Join(t.TempDir(), "semadex-go-debug")
	if out, err := exec.Command("go", "build", "-o", program, ".").CombinedOutput(); err != nil {
		t.Fatalf("%s", out)
	}
	dir := project(t)

	t.Run("breakpoint", func(t *testing.T) {
		c := start(t, program, dir, "go test ./shop -run TestTotal", map[string]any{"line": 12, "condition": "item.Price == 4"})
		id, name, line := c.top(c.until("stopped"))
		if name != "shop.(*Cart).Total" || line != 12 {
			t.Errorf("stopped in %s, line %v", name, line)
		}
		for _, q := range [][2]string{
			{"sum", "3"},
			{"c", `*shop.Cart {Items: []*shop.Item len: 2, cap: 2, [*{Name: "tea", Price: 3},*{Name: "cup", Price: 4}]}`},
			{"item.Price = 5", "done"},
			{"item.Price + 1", "6"},
		} {
			r := c.ask("evaluate", map[string]any{"expression": q[0], "frameId": id, "context": "repl"})
			if got, _ := r["result"].(string); !strings.HasPrefix(got, q[1]) || r["variablesReference"] != 0.0 {
				t.Errorf("%s: %v", q[0], r)
			}
		}
		if r := c.ask("evaluate", map[string]any{"expression": "nope", "frameId": id}); !strings.Contains(r["failed"].(string), "could not find symbol value for nope") {
			t.Error(r)
		}
	})
	t.Run("condition that can't be evaluated", func(t *testing.T) {
		// `item` is not there before the first round.
		c := start(t, program, dir, "go test ./shop -run TestTotal", map[string]any{"line": 11, "condition": "item.Price == 3"})
		said := c.until("breakpoint")["breakpoint"].(map[string]any)["message"].(string)
		if !strings.Contains(said, "could not find symbol item") {
			t.Error(said)
		}
		if r := c.until("exited"); r["exitCode"] != 0.0 {
			t.Error(r)
		}
	})
	t.Run("limits", func(t *testing.T) {
		for _, optimized := range []bool{false, true} {
			command := "go run ./limits"
			tests := [][2]string{
				{"never(1)", "never calls is not in it"},
				{"p.Escapes()", "only values on the heap allow"},
				{"p.Sum()", ""},
			}
			if optimized {
				command = "./limits.exe"
				build := exec.Command("go", "build", "-o", command, "./limits")
				build.Dir = dir
				if out, err := build.CombinedOutput(); err != nil {
					t.Fatalf("%s", out)
				}
				tests = [][2]string{{"never(1)", "build it with -gcflags"}, {"p.Sum()", "build it with -gcflags"}}
			}
			c := begin(t, program, dir, "launch", map[string]any{"command": strings.Fields(command), "cwd": dir}, map[string]any{"line": 18})
			id, _, _ := c.top(c.until("stopped"))
			c.ask("scopes", map[string]any{"frameId": id})
			for _, q := range tests {
				r := c.ask("evaluate", map[string]any{"expression": q[0], "frameId": id})
				if failed, _ := r["failed"].(string); !strings.Contains(failed, q[1]) || (q[1] == "") != (failed == "") {
					t.Errorf("optimized %v, %s: %v", optimized, q[0], r)
				}
			}
			c.ask("disconnect", map[string]any{"terminateDebuggee": true})
		}
	})
	t.Run("core", func(t *testing.T) {
		build := exec.Command("go", "test", "-c", "-gcflags=all=-N -l", "-o", "shop.exe", "./shop")
		build.Dir = dir
		if out, err := build.CombinedOutput(); err != nil {
			t.Fatalf("%s", out)
		}
		crash := exec.Command("sh", "-c", "ulimit -c unlimited; ./shop.exe -test.run TestCrash")
		crash.Dir, crash.Env = dir, append(os.Environ(), "GOTRACEBACK=crash")
		crash.Run()
		left, _ := filepath.Glob(filepath.Join(dir, "core*"))
		if len(left) == 0 || runtime.GOOS != "linux" {
			t.Skip("this system keeps no core file there")
		}
		c := start(t, program, dir, "dlv core ./shop.exe "+left[0])
		stop := c.until("stopped")
		frames := c.ask("stackTrace", map[string]any{"threadId": stop["threadId"], "levels": 50})["stackFrames"].([]any)
		for _, f := range frames {
			if f := f.(map[string]any); f["name"] == "shop.Crash" {
				if r := c.ask("evaluate", map[string]any{"expression": "c", "frameId": f["id"]}); r["result"] != "*shop.Cart nil" {
					t.Error(r)
				}
				return
			}
		}
		t.Error(frames)
	})
	t.Run("log", func(t *testing.T) {
		c := start(t, program, dir, "go test ./shop -run TestTotal", map[string]any{"line": 12, "logMessage": "price {item.Price}"})
		for _, want := range []string{"price 3", "price 4"} {
			for {
				r := c.until("output")
				if r["category"] == "console" {
					if strings.TrimSpace(r["output"].(string)) != want {
						t.Errorf("%v, not %s", r, want)
					}
					break
				}
			}
		}
		if r := c.until("exited"); r["exitCode"] != 0.0 {
			t.Error(r)
		}
	})
	t.Run("input", func(t *testing.T) {
		c := start(t, program, dir, "go run ./reads")
		if r := c.until("output"); r["output"] != "0 <nil>\n" {
			t.Error(r)
		}
		if r := c.until("exited"); r["exitCode"] != 0.0 {
			t.Error(r)
		}
	})
	t.Run("attach", func(t *testing.T) {
		server := filepath.Join(t.TempDir(), "server")
		build := exec.Command("go", "build", "-trimpath", "-gcflags=all=-N -l", "-o", server, "./server")
		build.Dir = dir
		if out, err := build.CombinedOutput(); err != nil {
			t.Fatalf("%s", out)
		}
		running := exec.Command(server)
		said, _ := running.StdoutPipe()
		if err := running.Start(); err != nil {
			t.Fatal(err)
		}
		defer running.Process.Kill()
		c := begin(t, program, dir, "attach", map[string]any{"pid": running.Process.Pid, "cwd": dir}, map[string]any{"line": 12})
		stop := c.until("stopped")
		id, name, line := c.top(stop)
		if name != "shop.(*Cart).Total" || line != 12 {
			t.Errorf("stopped in %s, line %v", name, line)
		}
		if r := c.ask("evaluate", map[string]any{"expression": "item.Name", "frameId": id}); r["result"] != `"tea"` {
			t.Error(r)
		}
		c.ask("setBreakpoints", map[string]any{"source": map[string]any{"path": filepath.Join(dir, "shop/shop.go")}, "breakpoints": []any{}})
		c.ask("disconnect", map[string]any{"terminateDebuggee": false})
		c = begin(t, program, dir, "attach", map[string]any{"pid": running.Process.Pid, "cwd": dir})
		c.send("pause", map[string]any{"threadId": 1})
		if stop := c.until("stopped"); stop["reason"] != "pause" {
			t.Error(stop)
		}
		// It goes on after we leave.
		c.ask("disconnect", map[string]any{"terminateDebuggee": false})
		if line, err := bufio.NewReader(said).ReadString('\n'); err != nil || line != "3\n" {
			t.Errorf("%q, %v", line, err)
		}
		for _, bad := range []struct {
			pid int
			why string
		}{{os.Getpid() + 1<<22, "is running"}, {1, ""}} {
			if _, err := attach(t.Context(), fmt.Appendf(nil, `{"pid": %d, "cwd": %q}`, bad.pid, dir)); err == nil || !strings.Contains(err.Error(), bad.why) {
				t.Errorf("%d: %v", bad.pid, err)
			}
		}
	})
	t.Run("panic", func(t *testing.T) {
		c := start(t, program, dir, "go test ./shop -run TestCrash")
		if _, name, line := c.top(c.until("stopped")); name != "shop.Crash" || line != 17 {
			t.Errorf("stopped in %s, line %v", name, line)
		}
	})
}
