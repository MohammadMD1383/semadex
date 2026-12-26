// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

// The type arguments that Go infers are found before a call is inlined.
func TestInlineGeneric(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- lib/lib.go --
package lib

type Named struct{}

func Hidden() []Named { return nil }

func Map[T, R any](in []T, f func(T) R) []R {
	out := make([]R, 0, len(in))
	for _, x := range in {
		out = append(out, f(x))
	}
	return out
}

func First[T any](in []T, or T) T {
	var zero T
	if len(in) == 0 {
		return zero
	}
	return in[0]
}
-- a.go --
package m

import (
	"fmt"
	"time"

	"example.com/m/lib"
)

func keep[T any](v T) *T { p := new(T); *p = v; return p }

func one() {
	names := lib.Map([]time.Duration{1}, func(d time.Duration) string { return d.String() })
	fmt.Println(names)
}

func two() {
	fmt.Println(*keep(1), *keep("a"))
	fmt.Println(*keep[int](1))
}

func three() (string, int) { return lib.First([]string{"a"}, "b"), lib.First([]int{1}, 2) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		for _, test := range []struct{ at, kind, name, file, want string }{
			{`lib.(Map)`, "refactor.inline.call", "", "a.go", "make([]string, 0, len("},
			{`(keep)\[T`, "refactor.inline.all", "", "a.go", "new(string)"},
		} {
			got, refused := refactor(t, env, "a.go", test.at, test.kind, test.name)
			t.Logf("%s %s\n%s", test.at, refused, got["a.go"])
			if !strings.Contains(got[test.file], test.want) {
				t.Errorf("%s: %s\n%s", test.at, refused, got[test.file])
			}
		}
		got, refused := refactor(t, env, "lib/lib.go", `(or) T`, "refactor.rewrite.removeUnusedParam", "")
		if !strings.Contains(got["a.go"], `return lib.First([]string{"a"}), lib.First([]int{1})`) {
			t.Errorf("removing a parameter: %s\n%s", refused, got["a.go"])
		}
	})
}
