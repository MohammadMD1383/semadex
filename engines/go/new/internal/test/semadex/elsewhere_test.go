// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"runtime"
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

// What is missing in a build that the project can't mean is no error.
func TestNotMeant(t *testing.T) {
	otherOS := "windows"
	if runtime.GOOS == "windows" {
		otherOS = "linux"
	}
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- app/app.go --
package app

import "example.com/m/mobile"

var K mobile.Kind
-- app/x_windows.go --
package app

var W = K.Nope
-- mobile/m.go --
//go:build !windows

package mobile

type Kind int
-- other/o.go --
package other
-- other/o_tamago.go --
//go:build tamago

package other

import "runtime"

var X = runtime.OnlyThere()
-- vm/vm.go --
package vm
-- vm/vm_mipsle.go --
package vm

func Read() {}
-- vm/user/u_ziren.go --
//go:build ziren

package user

import "example.com/m/vm"

func F() { vm.Read(); vm.Nowhere() }
-- vm/user/u.go --
package user
-- res/r.go --
package res

import (
	"io"
	"text/template"
)

type Resource struct{ Text []byte }

var binary = &Resource{Text: []byte("a {{\x10")}
var good = &Resource{Text: []byte("{{.}}")}
var bad = &Resource{Text: []byte("{{end}}")}

func Show() {
	template.Must(template.New("a").Parse(string(good.Text))).Execute(io.Discard, 1)
	template.Must(template.New("b").Parse(string(bad.Text))).Execute(io.Discard, 1)
}
`
	WithOptions(options()).Run(t, strings.ReplaceAll(files, "windows", otherOS), func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
res/r.go:12 unexpected {{end}}
vm/user/u_ziren.go:7 undefined: vm.Nowhere
`)
	})
}

// After a clone without its submodules.
func TestMissingFolders(t *testing.T) {
	const files = `
-- go.work --
go 1.26

use (
	./a
	./gone
)
-- a/go.mod --
module example.com/a

go 1.26

require (
	example.com/lib v1.0.0
	example.com/ok v1.0.0
)

replace (
	example.com/lib => ../lib
	example.com/ok => ../ok
)
-- a/a.go --
package a

import "example.com/ok"

var X string = ok.F()
-- a/b/b.go --
package b

import "example.com/lib/sub"

var X = sub.F()
-- ok/go.mod --
module example.com/ok

go 1.26
-- ok/ok.go --
package ok

func F() int { return 1 }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `a/a.go:5 cannot use ok.F() (value of type int) as string value in variable declaration
a/b/b.go:3 could not import example.com/lib/sub (go.mod replaces its module with ../lib, which does not exist)
go.work:5 directory ./gone does not contain a module, so nothing builds with this file; the modules are read without it`)
	})
}

// A compiler brings a standard library that only itself can build.
func TestOwnLibrary(t *testing.T) {
	const files = `
-- go.mod --
module example.com/compiler

go 1.26
-- main.go --
package main

var x int = ""
-- src/runtime/runtime.go --
package runtime

import "machine"

var x = machine.Pin(1)
-- src/runtime/runtime_rare.go --
//go:build arm64 && rare

package runtime

var y = nothing
-- src/reflect/type.go --
package reflect

func broken() int { return missing }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `main.go:3 cannot use "" (untyped string constant) as int value in variable declaration`)
	})
}

// Code for an experiment of Go is checked with that experiment.
func TestExperiment(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- on.go --
//go:build goexperiment.heapminimum512kib

package m

func small() int { return "" }

func user() int { return small() }
-- never.go --
//go:build goexperiment.nosuchthing

package m

func odd() int { return 1 }
-- a.go --
package m
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		got := strings.Join(checkAll(t, env), "\n")
		if !strings.Contains(got, "on.go:5 cannot use") {
			t.Errorf("no error in on.go: %s", got)
		}
		env.OpenFile("on.go")
		if refs := env.References(env.RegexpSearch("on.go", `func ()small`)); len(refs) != 2 {
			t.Errorf("found %d uses, want 2", len(refs))
		}
		env.OpenFile("never.go")
		_, err := env.Editor.References(env.Ctx, env.RegexpSearch("never.go", `func ()odd`))
		if want := "never.go is not in the build because of `//go:build goexperiment.nosuchthing`"; err == nil || !strings.Contains(err.Error(), want) {
			t.Errorf("got %v, want %s", err, want)
		}
	})
}

// A file that only keeps tools in go.mod may import a library that does the same.
func TestToolsOfLibrary(t *testing.T) {
	const proxy = `
-- example.com/gen@v1.0.0/go.mod --
module example.com/gen

go 1.26
-- example.com/gen@v1.0.0/tools.go --
//go:build tools

package gen

import _ "example.com/gen/cmd/gen"
-- example.com/gen@v1.0.0/gen.go --
package gen
-- example.com/gen@v1.0.0/cmd/gen/main.go --
package main

func main() {}
`
	const files = `
-- go.mod --
module example.com/m

go 1.26

require example.com/gen v1.0.0
-- a.go --
package m

import _ "example.com/gen"
-- tools.go --
//go:build tools

package m

import _ "example.com/gen"
`
	WithOptions(options(), ProxyFiles(proxy), WriteGoSum(".")).Run(t, files, func(t *testing.T, env *Env) {
		if got := checkAll(t, env); len(got) > 0 {
			t.Errorf("got %s", strings.Join(got, "\n"))
		}
	})
}
