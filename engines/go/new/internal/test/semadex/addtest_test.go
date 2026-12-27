// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestAddTest(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

type Item struct{ ID int }

type hidden struct{}

func Sum(a, b int) (n int, ok bool) { return a + b, true }

func Items() []Item { return nil }

func Later() func() { return nil }

func Keys[M ~map[K]V, K comparable, V int | bool](m M) []K { return nil }

func New[T any]() (t T) { return }

func Tested() {}

func small(hidden) int { return 1 }

func Named(name string, want int) string { return name }
-- a_test.go --
package m_test

import "testing"

func TestTested(t *testing.T) {}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		for _, test := range []struct{ at, file, want string }{
			{`func ()Sum`, "a_test.go", "got, got2 := m.Sum(tt.a, tt.b)\n\t\t\tif got != tt.want {\n\t\t\t\tt.Errorf(\"Sum() = %v, want %v\", got, tt.want)\n\t\t\t}\n\t\t\tif got2 != tt.want2 {"},
			{`func ()Items`, "a_test.go", "if !reflect.DeepEqual(got, tt.want) {"},
			{`func ()Later`, "a_test.go", "if (got == nil) != (tt.want == nil) {\n\t\t\t\tt.Errorf(\"Later() = %p, want %p\""},
			{`func ()Keys`, "a_test.go", "m    map[string]int"},
			{`func ()Keys`, "a_test.go", "got := m.Keys[map[string]int, string, int](tt.m)"},
			{`func ()New`, "a_test.go", "got := m.New[string]()"},
			{`func ()Named`, "a_test.go", "m.Named(tt.argName, tt.argWant)"},
			{`func ()Tested`, "", "a_test.go has TestTested already"},
			{`func ()small`, "a_internal_test.go", "package m\n"},
		} {
			got, problem := refactor(t, env, "a.go", test.at, "refactor.rewrite.addTest", "")
			if !strings.Contains(got[test.file], test.want) && !strings.Contains(problem, test.want) {
				t.Errorf("%s: %s\n%s", test.at, problem, got[test.file])
			}
		}
	})
}

// Go 1.27 has methods with type parameters.
func TestGenericMethod(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.27
-- a.go --
package m

type List struct{ items []any }

func (l List) Each[T any](f func(T)) {
	for _, item := range l.items {
		f(item.(T))
	}
}

func use() { List{}.Each(func(string) {}) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		actions, err := env.Editor.CodeAction(env.Ctx, env.RegexpSearch("a.go", `\) ()Each`), nil, protocol.CodeActionUnknownTrigger)
		if err != nil {
			t.Fatal(err)
		}
		for _, action := range actions {
			if strings.Contains(action.Title, "test") || strings.Contains(action.Title, "Inline every") {
				t.Errorf("offered: %s", action.Title)
			}
		}
	})
}
