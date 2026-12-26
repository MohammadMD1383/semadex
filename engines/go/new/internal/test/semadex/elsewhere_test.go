// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

// What is missing in a build that the project can't mean is no error.
func TestNotMeant(t *testing.T) {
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
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `
res/r.go:12 unexpected {{end}}
vm/user/u_ziren.go:7 undefined: vm.Nowhere
`)
	})
}
