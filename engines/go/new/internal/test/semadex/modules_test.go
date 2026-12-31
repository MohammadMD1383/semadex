// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"runtime"
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

func otherBuildOS() string {
	if runtime.GOOS == "windows" {
		return "linux"
	}
	return "windows"
}

func modulesFixture() string {
	return strings.ReplaceAll(modules, "windows", otherBuildOS())
}

// Modules of one repository that use each other through `replace`, without a go.work.
const modules = `
-- lib/go.mod --
module example.com/lib

go 1.26
-- lib/lib.go --
package lib

func Hello() int { return 1 }

func use() { Hello() }
-- app/go.mod --
module example.com/app

go 1.26

require example.com/lib v0.0.0

replace example.com/lib => ../lib
-- app/main.go --
package main

import "example.com/lib"

func main() { lib.Hello() }
-- app/main_windows.go --
package main

import "example.com/lib"

func init() { lib.Hello() }
-- alone/go.mod --
module example.com/alone

go 1.26
-- alone/a.go --
package alone

func Hello() {}

var x int = ""
`

func TestModules(t *testing.T) {
	for _, from := range []string{"lib/lib.go", "app/main.go"} {
		Run(t, modulesFixture(), func(t *testing.T, env *Env) {
			compare(t, checkAll(t, env), `alone/a.go:5 cannot use "" (untyped string constant) as int value in variable declaration`)
			env.OpenFile(from)
			at := env.RegexpSearch(from, `Hello`)
			if n := len(env.References(at)); n != 4 {
				t.Errorf("%s: %d references", from, n)
			}
			env.Rename(at, "Hi")
			env.SaveBuffer(from)
			env.CheckForFileChanges()
			env.AfterChange()
			compare(t, checkAll(t, env), `alone/a.go:5 cannot use "" (untyped string constant) as int value in variable declaration`)
		})
	}
}

func TestRefactorAcrossModules(t *testing.T) {
	otherMain := "app/main_" + otherBuildOS() + ".go"
	for _, test := range []struct{ kind, param, want string }{
		{"refactor.rewrite.changeSignature", "(greeting string = \"hi\") int", `lib.Hello("hi")`},
		{"refactor.move.moveDeclaration", "lib/greet/greet.go", `greet.Hello()`},
		{"refactor.inline.all", "", "func main() { _ = 1 }"},
	} {
		t.Run(test.kind, func(t *testing.T) {
			WithOptions(options()).Run(t, modulesFixture(), func(t *testing.T, env *Env) {
				files, refused := refactor(t, env, "lib/lib.go", `func (Hello)`, test.kind, test.param)
				if refused != "" {
					t.Fatal(refused)
				}
				for _, f := range []string{"app/main.go", otherMain} {
					if !strings.Contains(files[f], strings.Replace(test.want, "main()", map[string]string{"app/main.go": "main()", otherMain: "init()"}[f], 1)) {
						t.Errorf("%s:\n%s", f, files[f])
					}
				}
			})
		})
	}
	WithOptions(options()).Run(t, modulesFixture()+"-- lib/other.go --\npackage lib\n\nfunc Bye() {}\n-- app/bye.go --\npackage main\n\nimport \"example.com/lib\"\n\nfunc init() { lib.Bye() }\n", func(t *testing.T, env *Env) {
		if _, refused := refactor(t, env, "lib/other.go", `func (Bye)`, "refactor.delete.safe", ""); !strings.Contains(refused, "the module in") {
			t.Errorf("a function that another module uses was deleted: %q", refused)
		}
	})
}

// A library can use what is declared here, where a module builds it with this code.
func TestLibraryUsesIt(t *testing.T) {
	const proxy = `
-- example.com/widgets@v1.0.0/go.mod --
module example.com/widgets

go 1.26

require example.com/ui v1.0.0
-- example.com/widgets@v1.0.0/widgets.go --
package widgets

import "example.com/ui"

func Blink() ui.Msg { return nil }
-- example.com/ui@v1.0.0/go.mod --
module example.com/ui

go 1.26
-- example.com/ui@v1.0.0/ui.go --
package ui

type Msg any
`
	const files = `
-- go.mod --
module example.com/ui

go 1.26
-- ui.go --
package ui

type Msg any

type Other any
-- examples/go.mod --
module example.com/ui/examples

go 1.26

require (
	example.com/ui v1.0.0
	example.com/widgets v1.0.0
)

replace example.com/ui => ../
-- examples/main.go --
package main

import (
	"example.com/ui"
	"example.com/widgets"
)

func main() {
	var m ui.Msg = widgets.Blink()
	_ = m
	var _ ui.Other
}
`
	WithOptions(options(), ProxyFiles(proxy), WriteGoSum("examples")).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("ui.go")
		const why = "example.com/widgets@v1.0.0/widgets.go uses it too"
		if _, refused := refactor(t, env, "ui.go", `type (Msg)`, "refactor.move.moveDeclaration", "msg/msg.go"); !strings.Contains(refused, why) {
			t.Errorf("move: %q", refused)
		}
		if err := env.Editor.Rename(env.Ctx, env.RegexpSearch("ui.go", `type (Msg)`), "Message"); err == nil || !strings.Contains(err.Error(), why) {
			t.Errorf("rename: %v", err)
		}
		env.Rename(env.RegexpSearch("ui.go", `type (Other)`), "Another")
	})
}

// Where nothing names a method, a type can still need it.
func TestMethodNeededElsewhere(t *testing.T) {
	const files = `
-- go.mod --
module example.com/log

go 1.26
-- log.go --
package log

type Logger struct{ on bool }

func New() *Logger { return &Logger{true} }

func (l *Logger) Less(i, j int) bool { return l.on }

func (l *Logger) Len() int { return 0 }

func (l *Logger) Swap(i, j int) {}

func (l *Logger) Free() bool { return l.on }
-- test/go.mod --
module example.com/log/test

go 1.26

require example.com/log v1.0.0

replace example.com/log => ../
-- test/main.go --
package main

import (
	"sort"

	"example.com/log"
)

func main() { sort.Sort(log.New()) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("log.go")
		const why = "missing method Less"
		if _, refused := refactor(t, env, "log.go", `\) (Less)\(`, "refactor.rewrite.invertBoolean", ""); !strings.Contains(refused, why) {
			t.Errorf("turning it around: %q", refused)
		}
		if err := env.Editor.Rename(env.Ctx, env.RegexpSearch("log.go", `\) (Less)\(`), "W"); err == nil || !strings.Contains(err.Error(), why) {
			t.Errorf("rename: %v", err)
		}
		env.Rename(env.RegexpSearch("log.go", `\) (Free)\(`), "Open")
	})
}

func TestTasksAcrossModules(t *testing.T) {
	files := modulesFixture() + `
-- lib/more.go --
package lib

func Only() {}

func Nowhere() {}
-- app/main_test.go --
package main

import (
	"testing"

	"example.com/lib"
)

func TestOnly(t *testing.T) { lib.Only() }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		for range 2 {
			got := shapeText(t, env, "unused", "--public")
			for _, want := range []string{"Nothing uses (3):\n  alone/a.go:5 var x\n  lib/lib.go:5 func use\n  lib/more.go:5 func Nowhere", "Only tests use (1):\n  lib/more.go:3 func Only"} {
				if !strings.Contains(got, want) {
					t.Errorf("no %q in\n%s", want, got)
				}
			}
			if got := shapeText(t, env, "affected-tests", "lib/more.go"); got != "1 test of 1 can notice 1 file:\n  go test -C app ." {
				t.Errorf("got\n%s", got)
			}
			env.OpenFile("app/main.go") // brings a view of its module
		}
	})
}
