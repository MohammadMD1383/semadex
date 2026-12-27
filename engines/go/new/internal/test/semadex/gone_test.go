// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

// A package whose only file is deleted and comes back, as when switching branches.
func TestPackageIsGoneAndBack(t *testing.T) {
	const lib = "package lib\n\nfunc F() int { return 1 }\n"
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- lib/lib.go --
` + lib + `
-- a/a.go --
package a

import "example.com/m/lib"

var A, Z = lib.F(), lib.F()
-- b/b.go --
package b

import "example.com/m/lib"

var B int = lib.F()
-- d/d_windows.go --
package d

import "example.com/m/lib"

var D int = lib.F()
-- c/c.go --
package c

import (
	"example.com/m/a"
	"example.com/m/b"
)

var C = a.A + b.B
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OnceMet(InitialWorkspaceLoad)
		compare(t, checkAll(t, env), "")
		for range 2 {
			env.RemoveWorkspaceFile("lib/lib.go")
			env.AfterChange()
			gone := checkAll(t, env)
			for _, line := range gone {
				if !strings.Contains(line, "example.com/m/lib") {
					t.Errorf("not about the import: %s", line)
				}
			}
			if all := strings.Join(gone, "\n"); !strings.Contains(all, "a/a.go:3") || !strings.Contains(all, "b/b.go:3") || !strings.Contains(all, "d/d_windows.go:3") {
				t.Errorf("not every import is reported:\n%s", all)
			}
			env.WriteWorkspaceFile("lib/lib.go", lib)
			env.AfterChange()
			compare(t, checkAll(t, env), "")
		}
	})
}
