// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

// go test fails if an example has the name of something that is not there.
func TestRenameExamples(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

type Opener interface{ Open() }

type Box struct{}

func (b *Box) Open() {}

func Make() *Box { return &Box{} }

func Makes() {}

var _ Opener = &Box{}
-- a_test.go --
package m

func ExampleMake() { Make() }

func ExampleMake_second() { Make() }

func ExampleMakes() { Makes() }

func ExampleBox() {}

func ExampleBox_Open() { Make().Open() }

func ExampleBox_Open_twice() { Make().Open() }

func ExampleOpener_Open() {}
`
	for _, test := range []struct{ at, name, want string }{
		{`func (Make)\(`, "New", "ExampleNew ExampleNew_second ExampleMakes ExampleBox ExampleBox_Open ExampleBox_Open_twice ExampleOpener_Open"},
		{`func (Make)\(`, "build", "Example_build Example_build_second ExampleMakes ExampleBox ExampleBox_Open ExampleBox_Open_twice ExampleOpener_Open"},
		{`type (Box)`, "Chest", "ExampleMake ExampleMake_second ExampleMakes ExampleChest ExampleChest_Open ExampleChest_Open_twice ExampleOpener_Open"},
		{`{ (Open)\(`, "Unlock", "ExampleMake ExampleMake_second ExampleMakes ExampleBox ExampleBox_Unlock ExampleBox_Unlock_twice ExampleOpener_Unlock"},
	} {
		WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
			env.OpenFile("a.go")
			env.OpenFile("a_test.go")
			env.Rename(env.RegexpSearch("a.go", test.at), test.name)
			var got []string
			for line := range strings.Lines(env.BufferText("a_test.go")) {
				if name, ok := strings.CutPrefix(line, "func "); ok {
					got = append(got, name[:strings.Index(name, "(")])
				}
			}
			if strings.Join(got, " ") != test.want {
				t.Errorf("%s: got %s", test.name, strings.Join(got, " "))
			}
		})
	}
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		for _, test := range []struct{ file, at, op, param, why string }{
			{"a.go", `func (Makes)`, "refactor.inline.all", "", "`ExampleMakes` in a_test.go is an example of it"},
			{"a.go", `func (Makes)`, "refactor.move.moveDeclaration", "sub/b.go", "`ExampleMakes` in a_test.go is an example of it"},
			{"a_test.go", `func (ExampleMakes)`, "refactor.rewrite.changeSignature", "(n int = 1)", "given by go test"},
		} {
			if _, refused := refactor(t, env, test.file, test.at, test.op, test.param); !strings.Contains(refused, test.why) {
				t.Errorf("%s: %q", test.op, refused)
			}
		}
		if got, refused := refactor(t, env, "a.go", `func (Makes)`, "refactor.move.moveDeclaration", "b.go"); len(got) == 0 {
			t.Errorf("move in the package: %q", refused)
		}
	})
}
