// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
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
			compare(t, checkAll(t, env), `alone/a.go:5 cannot use "" (untyped string constant) as int value in variable declaration`)
		})
	}
}

func TestRefactorAcrossModules(t *testing.T) {
	for _, test := range []struct{ kind, param, want string }{
		{"refactor.rewrite.changeSignature", "(greeting string = \"hi\") int", `lib.Hello("hi")`},
		{"refactor.move.moveDeclaration", "lib/greet/greet.go", `greet.Hello()`},
		{"refactor.inline.all", "", "func main() { _ = 1 }"},
	} {
		t.Run(test.kind, func(t *testing.T) {
			WithOptions(options()).Run(t, modules, func(t *testing.T, env *Env) {
				files, refused := refactor(t, env, "lib/lib.go", `func (Hello)`, test.kind, test.param)
				if refused != "" {
					t.Fatal(refused)
				}
				for _, f := range []string{"app/main.go", "app/main_windows.go"} {
					if !strings.Contains(files[f], strings.Replace(test.want, "main()", map[string]string{"app/main.go": "main()", "app/main_windows.go": "init()"}[f], 1)) {
						t.Errorf("%s:\n%s", f, files[f])
					}
				}
			})
		})
	}
	WithOptions(options()).Run(t, modules+"-- lib/other.go --\npackage lib\n\nfunc Bye() {}\n-- app/bye.go --\npackage main\n\nimport \"example.com/lib\"\n\nfunc init() { lib.Bye() }\n", func(t *testing.T, env *Env) {
		if _, refused := refactor(t, env, "lib/other.go", `func (Bye)`, "refactor.delete.safe", ""); !strings.Contains(refused, "the module in") {
			t.Errorf("a function that another module uses was deleted: %q", refused)
		}
	})
}
