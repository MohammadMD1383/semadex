// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"os/exec"
	"regexp"
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
	"golang.org/x/tools/gopls/internal/test/integration/fake"
	"golang.org/x/tools/internal/testenv"
)

const tested = `
-- go.mod --
module example.com/m

go 1.26
-- shop/shop.go --
package shop

func Sum(prices ...int) (sum int) {
	for _, p := range prices {
		if p < 0 {
			panic("negative")
		}
		sum += p
	}
	return sum
}

func Free(n int) bool {
	if n == 0 {
		return true
	}
	return false
}
-- shop/shop_test.go --
package shop

import (
	"os"
	"testing"
)

func want(t *testing.T, got, want int) {
	t.Helper()
	if got != want {
		t.Errorf("got %d\nwant %d", got, want)
	}
}

func TestSum(t *testing.T) {
	t.Run("one two", func(t *testing.T) { want(t, Sum(1, 2), 3) })
	t.Run("wrong", func(t *testing.T) {
		want(t, Sum(1, 2), 4)
	})
}

func TestSkipped(t *testing.T) { t.Skip("later") }

func TestFree(t *testing.T) {
	if !Free(0) {
		t.Fatal("no")
	}
}

func TestNegative(t *testing.T) { Sum(-1) }
-- exit/exit_test.go --
package exit

import (
	"os"
	"testing"
)

func TestExit(t *testing.T) { println("bye"); os.Exit(3) }
-- broken/broken_test.go --
package broken

import "testing"

func TestBroken(t *testing.T) { nothing() }
`

// Times are not the same twice.
var seconds = regexp.MustCompile(`, \d+\.\d s`)

func TestResults(t *testing.T) {
	testenv.NeedsTool(t, "git")
	files := strings.Replace(tested, "import (\n\t\"os\"\n\t\"testing\"\n)\n\nfunc want", "import \"testing\"\n\nfunc want", 1)
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		git := func(args ...string) {
			t.Helper()
			cmd := exec.Command("git", append([]string{"-c", "user.name=x", "-c", "user.email=x@example.com"}, args...)...)
			cmd.Dir = env.Sandbox.Workdir.RootURI().Path()
			if out, err := cmd.CombinedOutput(); err != nil {
				t.Fatalf("%v: %s", err, out)
			}
		}
		git("init", "-q")
		git("add", ".")
		git("commit", "-q", "-m", "first")
		say := func(task, args, want string) {
			t.Helper()
			got := seconds.ReplaceAllString(shapeText(t, env, task, strings.Fields(args)...), "")
			if got != strings.TrimSpace(want) {
				t.Errorf("%s %s: got\n%s\nwant\n%s", task, args, got, want)
			}
		}
		say("tests", "shop/shop_test.go:13", `1 test passed in 1 package.`)
		say("tests", "TestFree TestSkipped", `
1 failed, 1 passed, 1 skipped in 3 packages.

broken/broken_test.go:5: example.com/m/broken
  broken/broken_test.go:5:33: undefined: nothing`)
		say("tests", "shop exit", `
3 failed, 2 passed, 1 skipped in 2 packages.

exit/exit_test.go:8: TestExit
  bye
  did not finish: the program of the tests ended before it

shop/shop_test.go:15: TestSum/wrong
  shop/shop_test.go:15: got 3
      want 4

shop/shop.go:6: TestNegative
  panic: negative [recovered, repanicked]
  at example.com/m/shop.Sum  shop/shop.go:6
  at example.com/m/shop.TestNegative  shop/shop_test.go:27`)
		say("tests", "shop/shop_test.go:16 --times 3", `
1 failed, 0 passed in 1 package, each 3 times.

shop/shop_test.go:15: TestSum/wrong (failed 3 of 3 times)
  shop/shop_test.go:15: got 3
      want 4`)
		say("tests", "shop/shop.go:3", `shop/shop.go:3 is no file of tests; `+"`tests shop/shop.go:3 --affected`"+` runs the tests that get there`)
		say("tests", "shop/none_test.go", `there is no shop/none_test.go`)
		say("tests", "shop/shop.go:14 --affected", `
1 test passed in 1 package.
These are the 1 of 6 tests that can notice the change.`)
		say("coverage", "shop -- -skip=TestNegative|TestSum/wrong", `
Tests run 6 of 8 statements, 75%.
Ran only the 3 of 6 tests that can get there.
Lines that no test runs:
   75%  shop/shop.go: 6, 17`)
		// A test that panics takes nothing along.
		say("coverage", "shop/shop.go", `
Tests run 6 of 8 statements, 75%.
Ran only the 3 of 6 tests that can get there.
Failed or panicked, so more might run:
  TestSum
  TestNegative
Lines that no test runs:
   75%  shop/shop.go: 6, 17`)
		say("tests", "--affected", `git shows no change since HEAD; name files, or a commit with --since`)
		env.OpenFile("shop/shop.go")
		env.RegexpReplace("shop/shop.go", "return false", "return n < 0")
		env.SaveBuffer("shop/shop.go")
		say("coverage", "--since HEAD", `
Tests run 0 of 1 changed statements, 0%.
Ran only the 1 of 6 tests that can get there.
Lines that no test runs:
    0%  shop/shop.go: 17`)
	})
}

func TestAPIDiff(t *testing.T) {
	const library = `
-- example.com/lib@v1.0.0/go.mod --
module example.com/lib

go 1.26
-- example.com/lib@v1.0.0/lib.go --
package lib

func Used() int { return 1 }

func Gone() {}

type Store interface{ Get() int }

type T struct{}

func (T) Do(n int) {}
-- example.com/lib@v1.1.0/go.mod --
module example.com/lib

go 1.26
-- example.com/lib@v1.1.0/lib.go --
package lib

func Used() string { return "" }

func New() {}

type Store interface {
	Get() int
	Put(int)
}

type T struct{}

func (T) Do(n int) {}
`
	proxy, err := fake.WriteProxy(t.TempDir(), fake.UnpackTxt(library))
	if err != nil {
		t.Fatal(err)
	}
	for k, v := range map[string]string{"GOPROXY": proxy, "GONOSUMDB": "*", "GONOSUMCHECK": "1", "GOFLAGS": "-modcacherw", "GOMODCACHE": t.TempDir()} {
		t.Setenv(k, v)
	}
	const files = `
-- go.mod --
module example.com/m

go 1.26

require example.com/lib v1.0.0
-- main.go --
package main

import "example.com/lib"

func main() { println(lib.Used()); lib.T{}.Do(1) }

type own struct{}

func (*own) Get() int { return 1 }

type wrapped struct{ lib.Store }

func use(s lib.Store) int { return s.Get() }
`
	WithOptions(options(), ProxyFiles(library), WriteGoSum(".")).Run(t, files, func(t *testing.T, env *Env) {
		const want = `example.com/lib v1.0.0 to v1.1.0: 3 changes break callers, 2 of them used here; 1 addition.
Breaks callers, used here (2):
  lib.Store.Put: added to the interface, so types that implement it need it
    main.go:7
  lib.Used: changed from func() int to func() string
    main.go:5`
		if got := shapeText(t, env, "api-diff", "example.com/lib", "v1.1.0", "--used"); got != want {
			t.Errorf("got\n%s\nwant\n%s", got, want)
		}
		for what, want := range map[string]string{"io.ReadCloser": "Read(p []byte) (n int, err error)  from Reader", "example.com/lib.T": "func (T) Do(n int)", "example.com/lib": "type T struct{}"} {
			if got := shapeText(t, env, "package-api", what); !strings.Contains(got, want) {
				t.Errorf("no %q in\n%s", want, got)
			}
		}
		if got := shapeText(t, env, "api-diff", "example.com/lib"); got != want+`
Breaks callers, not used here (1):
  lib.Gone: removed
Added, or changed without harm (1):
  lib.New: added` {
			t.Errorf("got\n%s", got)
		}
	})
}

func TestProfile(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- shop/shop.go --
package shop

import "strings"

func Busy(n int) (sum int) {
	for i := range n {
		sum += len(strings.Repeat("ab", i%50))
	}
	return sum
}
-- shop/shop_test.go --
package shop

import "testing"

func BenchmarkBusy(b *testing.B) {
	for range b.N {
		Busy(1000)
	}
}
-- cmd/run/main.go --
package main

import (
	"fmt"
	"os"
	"time"

	"example.com/m/shop"
)

func main() {
	switch os.Args[1] {
	case "exit":
		for begin := time.Now(); time.Since(begin) < 300*time.Millisecond; {
			shop.Busy(1000)
		}
		os.Exit(3)
	case "serve":
		for {
			shop.Busy(1000)
		}
	case "panic":
		panic("no")
	}
	fmt.Println()
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		for _, test := range []struct {
			args string
			want []string
		}{
			{"./cmd/run exit", []string{"shop.Busy  shop/shop.go:5", "shop/shop.go:7  in shop.Busy", "main.main  cmd/run/main.go:11", "It ended with code 3", "make new objects"}},
			{"cmd/run/main.go exit", []string{"shop.Busy  shop/shop.go:5"}},
			{"--seconds 1 run ./cmd/run serve", []string{"shop.Busy  shop/shop.go:5"}},
			{"test ./shop -bench Busy -benchtime 500ms", []string{"BenchmarkBusy", "shop.Busy  shop/shop.go:5"}},
			{"./shop -bench=Busy -benchtime 500ms", []string{"shop.BenchmarkBusy  shop/shop_test.go:5"}},
			{"./cmd/run panic", []string{"ended before it could write", "panic: no"}},
			{"./shop", []string{"./shop is no program"}},
			{"4711", []string{"serves net/http/pprof"}},
		} {
			text := shapeText(t, env, "profile", strings.Fields(test.args)...)
			for _, want := range test.want {
				if !strings.Contains(text, want) {
					t.Errorf("%s: want %q in\n%s", test.args, want, text)
				}
			}
		}
	})
}
