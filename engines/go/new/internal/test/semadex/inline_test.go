// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestInlineVariable(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import "fmt"

type box struct{ n int }

func only(a int) string {
	text := fmt.Sprint(a)
	return "a" + text
}

func twice(a int) string {
	line := fmt.Sprint(a)
	println(line)
	return line
}

func written(b *box) int {
	size := b.n
	b.n = 3
	return size
}

func assigned(a int) int {
	sum := a + 1
	a = 4
	return sum * a
}

func loops(a int) {
	once := fmt.Sprint(a)
	for range 3 {
		println(once)
	}
}

func order(a int) string {
	first := fmt.Sprint(a)
	loops(a)
	return first
}

func plain(a, b int) int {
	total := a + b
	loops(a)
	return total * 2
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		for _, test := range []struct{ at, want string }{
			{`"a" \+ ()text`, "func only(a int) string {\n\treturn \"a\" + fmt.Sprint(a)\n}"},
			{`return ()line`, "`fmt.Sprint(a)` would run once more"},
			{`return ()size`, "line 20 changes a value between the variable and its use"},
			{`return ()sum`, "`a` gets another value on line 26"},
			{`println\(()once`, "`fmt.Sprint(a)` would run at another time, or several times"},
			{`return ()first`, "`loops()` on line 39 now runs after what `first` is given"},
			{`return ()total`, "func plain(a, b int) int {\n\tloops(a)\n\treturn (a + b) * 2\n}"},
		} {
			got, problem := refactor(t, env, "a.go", test.at, "refactor.inline.variable", "")
			if !strings.Contains(got["a.go"], test.want) && !strings.Contains(problem, test.want) {
				t.Errorf("%s: %s\n%s", test.at, problem, got["a.go"])
			}
		}
	})
}
