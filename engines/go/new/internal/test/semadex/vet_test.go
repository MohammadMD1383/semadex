// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

// What compiles but go vet would complain about.
func TestVetWouldComplain(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import (
	"sync"
	"sync/atomic"
)

type inner struct{ n atomic.Int64 }

type Server struct {
	once  sync.Once
	locks [2]inner
	mu    *sync.Mutex
}

type Sent struct {
	Plain int
	Other string ` + "`json:\"other\"`" + `
}

func run(err error) error {
	if err != nil {
		return err
	}
	println("on")
	if err == nil {
		println("last")
		return nil
	}
	return err
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		for field, want := range map[string]bool{"once": false, "locks": false, "mu": true, "Plain": false} {
			actions, err := env.Editor.CodeAction(env.Ctx, env.RegexpSearch("a.go", `\t()`+field+` `), nil, protocol.CodeActionUnknownTrigger)
			if err != nil {
				t.Fatal(err)
			}
			got := false
			for _, a := range actions {
				got = got || a.Kind == "refactor.rewrite.encapsulate"
			}
			if got != want {
				t.Errorf("getter for %s offered: %v, want %v", field, got, want)
			}
		}
		if _, refused := refactor(t, env, "a.go", `()if err != nil`, "refactor.rewrite.unwrap", ""); !strings.Contains(refused, "never run, after `return err`") {
			t.Errorf("unwrap: %q", refused)
		}
	})
}
