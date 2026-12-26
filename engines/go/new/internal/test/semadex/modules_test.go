// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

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
		Run(t, modules, func(t *testing.T, env *Env) {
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
			for _, f := range []string{"lib/lib.go", "app/main.go", "app/main_windows.go"} {
				t.Log(env.FileContent(f))
			}
			compare(t, checkAll(t, env), `alone/a.go:5 cannot use "" (untyped string constant) as int value in variable declaration`)
		})
	}
}
