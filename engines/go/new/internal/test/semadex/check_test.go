// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"fmt"
	"regexp"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
	"golang.org/x/tools/internal/testenv"
)

// checkAll returns the errors in all files, each as "path:line message".
func checkAll(t *testing.T, env *Env) (out []string) {
	t.Helper()
	report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
	if err != nil {
		t.Fatal(err)
	}
	for _, i := range report.Items {
		if f, ok := i.Value.(protocol.WorkspaceFullDocumentDiagnosticReport); ok {
			for _, d := range f.Items {
				if d.Severity == protocol.SeverityError {
					out = append(out, fmt.Sprintf("%s:%d %s", env.Sandbox.Workdir.URIToPath(f.URI), d.Range.Start.Line+1, d.MessageString()))
				}
			}
		}
	}
	slices.Sort(out)
	return out
}

func compare(t *testing.T, got []string, want string) {
	t.Helper()
	if got, want := strings.Join(got, "\n"), strings.TrimSpace(want); got != want {
		t.Errorf("got\n%s\nwant\n%s", got, want)
	}
}

// Files that need a C compiler for another system, and files that only say what they are not for.
func TestOtherSystems(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- c/w_windows.go --
package c

// int twice(int n);
import "C"

import "net"

var s string = 3

func Twice(n int) int { x := C.twice(C.int(n)); return int(x) }

func Dial() (net.Conn, error) { return net.Dial("tcp", 5) }
-- c/twice_windows.c --
int twice(int n) { return 2*n; }
-- c/o_windows.go --
package c

func other() int { return Twice(1) + nothing }
-- c/nocgo.go --
//go:build windows && !cgo

package c

func Twice(n int) int { return "a" }
-- c/rest.go --
//go:build !windows

package c

func Twice(n int) int { return n }
-- user/u_windows.go --
package user

import "example.com/m/c"

func F() string { return c.Twice(2) }
-- pure/linux.go --
//go:build linux

package pure

var x = "a"
-- pure/rest.go --
//go:build !linux && !windows

package pure

var x string = 4
var y = this_system_is_not_supported
`
	WithOptions(options(), EnvVars{"GOOS": "linux", "GOARCH": "amd64"}).Run(t, files, func(t *testing.T, env *Env) {
		const want = `
c/nocgo.go:5 cannot use "a" (untyped string constant) as int value in return statement
c/o_windows.go:3 undefined: nothing
c/w_windows.go:8 cannot use 3 (untyped int constant) as string value in variable declaration
c/w_windows.go:12 cannot use 5 (untyped int constant) as string value in argument to net.Dial
pure/rest.go:5 cannot use 4 (untyped int constant) as string value in variable declaration
user/u_windows.go:5 cannot use c.Twice(2) (value of type int) as string value in return statement
`
		lines := strings.Split(strings.TrimSpace(want), "\n")
		slices.Sort(lines)
		compare(t, checkAll(t, env), strings.Join(lines, "\n"))
	})
}

func TestTemplatesInTests(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- m.go --
package m

type User struct{ Name string }
-- m_test.go --
package m

import (
	"errors"
	"io"
	"testing"
	"text/template"
)

func TestChecked(t *testing.T) {
	if err := template.Must(template.New("a").Parse("{{.Name}} {{.Nope1}}")).Execute(io.Discard, User{}); err != nil {
		t.Fatal(err)
	}
	tmpl := template.Must(template.New("b").Parse("{{.Nope2}}"))
	err := tmpl.Execute(io.Discard, User{})
	if err != nil {
		t.Errorf("no: %v", err)
	}
	render(t, "{{.Nope3}}")
	if err := try("{{.Nope4}}"); err != nil {
		t.Fatal(err)
	}
}

func render(t *testing.T, text string) {
	err := template.Must(template.New("c").Parse(text)).Execute(io.Discard, User{})
	noError(t, err)
}

func noError(t *testing.T, err error) {}

func NoError(t *testing.T, err error) {}

func render2(t *testing.T, text string) {
	err := template.Must(template.New("c").Parse(text)).Execute(io.Discard, User{})
	NoError(t, err)
}

type page struct {
	t   *template.Template
	err error
}

func load(text string) *page {
	t, err := template.New("p").Parse(text)
	return &page{t, err}
}

func TestLoaded(t *testing.T) {
	if load("{{define").err == nil {
		t.Fatal("no error")
	}
	if err := load("{{1}}").t.Execute(io.Discard, 1); err != nil {
		t.Fatal(err)
	}
}

func try(text string) error {
	return template.Must(template.New("d").Parse(text)).Execute(io.Discard, User{})
}

func TestWanted(t *testing.T) {
	render2(t, "{{.Nope5}}")
	if err := template.Must(template.New("a").Parse("{{.Wanted}}")).Execute(io.Discard, User{}); err == nil {
		t.Fatal("no error")
	}
	if err := try("{{.Wanted}}"); !errors.Is(err, io.EOF) {
		t.Fatal(err)
	}
	for _, test := range []struct {
		text string
		bad  bool
	}{{"{{.Wanted}}", true}} {
		err := template.Must(template.New("a").Parse(test.text)).Execute(io.Discard, User{})
		if (err != nil) != test.bad {
			t.Fatal(err)
		}
	}
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		var got []string
		for _, e := range checkAll(t, env) {
			at, message, _ := strings.Cut(e, " ")
			_, name, _ := strings.Cut(message, "Nope")
			if name == "" {
				t.Errorf("%s", e)
			}
			got = append(got, at+" "+name[:1])
		}
		compare(t, got, `
m_test.go:11 1
m_test.go:14 2
m_test.go:19 3
m_test.go:20 4
m_test.go:63 5
`)
	})
}

// Several packages give their template to a function that makes it, and another executes it.
func TestTemplateMaker(t *testing.T) {
	const files = `
-- go.mod --
module example.com/vt

go 1.26
-- tpl/t.go --
package tpl

import (
	"strings"
	"text/template"
)

type Opt func(*S) error

func Template(raw string) Opt { return func(up *S) error { up.raw = raw; return nil } }

type S struct {
	raw  string
	tmpl *template.Template
}

func New(opts ...Opt) (up S, err error) {
	for _, o := range opts {
		o(&up)
	}
	t, err := template.New("template").Parse(up.raw)
	if err != nil {
		return S{}, err
	}
	up.tmpl = t
	return up, nil
}

func (up S) Generate(data any) (string, error) {
	var b strings.Builder
	err := up.tmpl.Execute(&b, data)
	return b.String(), err
}
-- types/t.go --
package types

type Meta struct{ Display, Role string }
-- a/a.go --
package a

import (
	"example.com/vt/tpl"
	"example.com/vt/types"
)

const def = ` + "`" + `x {{.Display}} {{.Rolle}}` + "`" + `

type A struct{ p tpl.S }

func (a *A) Init(s string) error {
	if s == "" {
		s = def
	}
	up, err := tpl.New(tpl.Template(s))
	if err != nil {
		return err
	}
	a.p = up
	_, err = a.p.Generate(types.Meta{})
	return err
}

func (a *A) New(m types.Meta) (string, error) { return a.p.Generate(m) }
-- b/b.go --
package b

import "example.com/vt/tpl"

const def = ` + "`" + `x {{.Type}}` + "`" + `

type Meta struct{ Type string }

func B() (string, error) {
	up, err := tpl.New(tpl.Template(def))
	if err != nil {
		return "", err
	}
	return up.Generate(Meta{"x"})
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
a/a.go:8 b.Meta has no field or method Rolle
a/a.go:8 types.Meta has no field or method Rolle
`)
	})
}

// Modules that the go.work of the project doesn't name are checked with the rest.
func TestOtherModules(t *testing.T) {
	const files = `
-- go.work --
go 1.26

use ./a
-- a/go.mod --
module example.com/a

go 1.26
-- a/a.go --
package a

var A string = 1
-- a/examples/go.mod --
module example.com/a/examples

go 1.26

require example.com/a v0.0.0

replace example.com/a => ../
-- a/examples/x.go --
package x

import "example.com/a"

var X int = a.A
-- tools/go.work --
go 1.26

use (
	./one
	./two
)
-- tools/one/go.mod --
module example.com/one

go 1.26
-- tools/one/one.go --
package one

var One string = 1
-- tools/two/go.mod --
module example.com/two

go 1.26
-- tools/two/two.go --
package two

import "example.com/one"

var Two int = one.One
-- testdata/go.mod --
module example.com/broken

go 1.26
-- testdata/x.go --
package broken

var X int = ""
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
a/a.go:3 cannot use 1 (untyped int constant) as string value in variable declaration
a/examples/x.go:5 cannot use a.A (variable of type string) as int value in variable declaration
tools/one/one.go:3 cannot use 1 (untyped int constant) as string value in variable declaration
tools/two/two.go:5 cannot use one.One (variable of type string) as int value in variable declaration
`)
	})
}

// The go command wants cgo to link programs for phones, and lists none of their imports without it.
func TestCheckProgramsForPhones(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- android/main_android.go --
package main

import "os"

func main() { os.Exit("") }
-- ios/main.go --
//go:build ios

package main

import "os"

func main() { os.Exit("") }
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
android/main_android.go:5 cannot use "" (untyped string constant) as int value in argument to os.Exit
ios/main.go:7 cannot use "" (untyped string constant) as int value in argument to os.Exit
`)
	})
}

// The go command loads nothing then, and one error says so instead of one for each import.
func TestCheckWithoutTidyModule(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26

require example.com/other v1.0.0
-- go.work --
go 1.99

use .
-- a/a.go --
package a

import "example.com/m/b"

var A = b.B
-- b/b.go --
package b

var B = (1
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, strings.Split(regexp.MustCompile(` \(running .*`).ReplaceAllString(strings.Join(checkAll(t, env), "\n"), ""), "\n"), `
b/b.go:3 expected ')', found newline
b/b.go:4 expected ';', found 'EOF'
go.mod:1 go.work requires go >= 1.99
`)
	})
}

// An empty go.mod only keeps a folder out of the module around it.
func TestCheckEmptyModule(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a/a.go --
package a
-- web/go.mod --
// Keeps this folder out.
-- web/tool.c --
int main() {}
-- draft/go.mod --
-- draft/a.go --
package draft

var A = (1
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
`)
		env.OpenFile("draft/a.go")
		compare(t, checkAll(t, env), `
draft/a.go:3 expected ')', found newline
draft/a.go:4 expected ';', found 'EOF'
`)
	})
}

// Types made of C ones are not known without the C code, but the rest of the file is.
func TestCheckMissingHeader(t *testing.T) {
	testenv.NeedsTool(t, "cgo")
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a/a.go --
package a

// #include "nowhere.h"
import "C"

type header C.struct_header
type handle *C.struct_file
type both [2]header

func size(h *header) int { return int(h.size) }

func open(h handle) bool { return h != nil }

func first(b both) int { return int(b[0].size) }

var x int = ""
`
	Run(t, files, func(t *testing.T, env *Env) {
		got := checkAll(t, env)
		if len(got) != 2 || !strings.HasPrefix(got[0], "a/a.go:16 cannot use") || !strings.HasPrefix(got[1], "a/a.go:3 ") {
			t.Errorf("got %q", got)
		}
	})
}

func TestCheckNoModule(t *testing.T) {
	const files = `
-- a.go --
package a // import "example.com/a"

import "example.com/b/v2"

var A = b.B
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), "\na.go:3 could not import example.com/b/v2 (without a go.mod, which `go mod init` makes, Go finds only the packages in GOROOT)\n")
	})
}

// The go command lists no import of a package of which one is no path at all.
func TestCheckBadImport(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package a

import (
	""
	"mime"
)

var A = mime.TypeByExtension("a")
-- b.go --
package a

import "fmt"

var B = fmt.Sprint(nothing)
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
a.go:4 invalid import path (empty string)
b.go:5 undefined: nothing
`)
	})
}

// The go command says of every file that its folder has two packages.
func TestCheckTwoPackages(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- shop/a.go --
package shopp

var A = 1
-- shop/b.go --
package shop

var B = 2
-- shop/c.go --
//go:build windows

package shop

var C = 3
-- shop/a_test.go --
package shop_test

import "example.com/m/shop"

var _ = shop.B
`
	Run(t, files, func(t *testing.T, env *Env) {
		const want = `
shop/a.go:1 package shopp; expected package shop
`
		compare(t, checkAll(t, env), want)
		env.WriteWorkspaceFile("shop/c.go", "package shop\n\nvar C = 3\n")
		env.CheckForFileChanges()
		env.AfterChange()
		compare(t, checkAll(t, env), want)
		env.WriteWorkspaceFile("shop/a.go", "package shop\n\nvar A = C\n")
		env.CheckForFileChanges()
		env.AfterChange()
		compare(t, checkAll(t, env), "")
	})
}
