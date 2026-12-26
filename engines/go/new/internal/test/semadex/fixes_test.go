// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestQuickFixes(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- t.go --
package m

type T struct{}
-- half.go --
package m

type half int

var _ interface{ A() } = half(0)
var _ interface {
	A()
	B()
} = half(0)
-- a.go --
package m

import (
	"os"
)

func f() (n int, t *T, err error) {
	x := os.ReadFile("a")
	_ = x
	return
}

func g() (int, *T, error) {
	y := os.ReadFile("b")
	_ = y
	t := T{}
	t.size = 3
	want(t)
	made = 1
	os.WriteFile("a", "text", 0o644)
	for i, v := range []int{1} {
		_ = v
	}
	z, ok := 1, true
	z, ok := 2, ok
	_ = z
}

func want(t *T) { return 5, "a" }

func b(b *B) { b.N = 3 }

type B struct{ N int }

type I interface{ M(string) }

func (b *B) M(name string) {}

func use(i I) {}

func d(b B, s struct{ a int }) int {
	use(b)
	use(*(&b))
	b.m("")
	s.c = "x"
	use2(&b)
	var i int64 = 1
	n := 2
	for i, v := range n {
	}
	if i == n {
	}
	_ = *n
	return 1, nil
}
-- k.go --
package m

import "reflect"

func kinds(k reflect.Kind) {
	switch k {
	case reflect.Int:
	}
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		found := env.Diagnostics("a.go")
		for _, test := range []struct{ at, title, file, want string }{
			{`x := os`, "Take the error too and handle it", "a.go", "x, err := os.ReadFile(\"a\")\n\tif err != nil {\n\t\treturn 0, nil, err\n\t}\n"},
			{`y := os`, "Take the error too and handle it", "a.go", "y, err := os.ReadFile(\"b\")\n\tif err != nil {\n\t\treturn 0, nil, err\n\t}\n"},
			{`y := os`, "Ignore the other results", "a.go", "y, _ := os"},
			{`t\.()size`, "Declare field T.size", "t.go", "type T struct {\n\tsize int\n}"},
			{`want\(()t\)`, "Use its address", "a.go", "want(&t)"},
			{`made`, "Create variable made", "a.go", "\tmade := 1\n"},
			{`"text"`, "Convert to []byte", "a.go", `[]byte("text")`},
			{`()i, v`, "Remove variable i", "a.go", "for _, v := range"},
			{`z, ok := 2`, "Assign with =", "a.go", "z, ok = 2, ok"},
			{`_ = z\n()}`, "Return zero values at the end", "a.go", "_ = z\n\n\treturn 0, nil, nil\n}"},
			{`use\(()b\)`, "Use its address", "a.go", "use(&b)"},
			{`use\(()\*`, "Remove the *", "a.go", "use((&b))"},
			{`b\.()m\(`, "Change m to M", "a.go", "b.M(\"\")"},
			{`s\.()c`, "Declare field c", "a.go", "struct {\n\ta int\n\tc string\n}"},
			{`use2`, "Change use2 to use", "a.go", "\tuse(&b)\n"},
			{`use2`, "Create function use2", "a.go", "func use2(b *B) {"},
			{`i, ()v := range n`, "Remove the second variable", "a.go", "for i := range n"},
			{`i == n`, "Convert n to int64", "a.go", "i == int64(n)"},
			{`\*()n`, "Remove the *", "a.go", "_ = n\n"},
			{`return 1, ()nil`, "Leave out the values that are too many", "a.go", "return 1\n"},
			{`return (5)`, "Change what the function returns to this", "a.go", "func want(t *T) (int, string) {"},
		} {
			rng := env.RegexpSearch("a.go", test.at).Range
			actions, err := env.Editor.Server.CodeAction(env.Ctx, &protocol.CodeActionParams{
				TextDocument: env.Editor.TextDocumentIdentifier("a.go"),
				Range:        rng,
				Context:      protocol.CodeActionContext{Only: []protocol.CodeActionKind{protocol.QuickFix}, Diagnostics: found},
			})
			if err != nil {
				t.Fatal(err)
			}
			var titles []string
			got := ""
			for _, a := range actions {
				titles = append(titles, a.Title)
				if a.Title != test.title {
					continue
				}
				done, err := env.Editor.Server.ResolveCodeAction(env.Ctx, &a)
				if err != nil {
					t.Fatal(err)
				}
				for _, c := range done.Edit.DocumentChanges {
					uri := c.TextDocumentEdit.TextDocument.URI
					if env.Sandbox.Workdir.URIToPath(uri) != test.file {
						continue
					}
					after, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, []byte(env.ReadWorkspaceFile(test.file))), protocol.AsTextEdits(c.TextDocumentEdit.Edits))
					if err != nil {
						t.Fatal(err)
					}
					got = string(after)
				}
			}
			if !strings.Contains(got, test.want) {
				t.Errorf("%s: got\n%s\n%s", test.at, strings.Join(titles, "\n"), got)
			}
		}
		// One of two missing methods is a step.
		env.OpenFile("half.go")
		actions, err := env.Editor.Server.CodeAction(env.Ctx, &protocol.CodeActionParams{
			TextDocument: env.Editor.TextDocumentIdentifier("half.go"),
			Range:        env.RegexpSearch("half.go", `\{ A\(\) \} = (half\(0\))`).Range,
			Context:      protocol.CodeActionContext{Only: []protocol.CodeActionKind{protocol.QuickFix}, Diagnostics: env.Diagnostics("half.go")},
		})
		if err != nil || len(actions) == 0 {
			t.Fatal(actions, err)
		}
		if _, err := env.Editor.Server.ResolveCodeAction(env.Ctx, &actions[0]); err != nil {
			t.Error(err)
		}
		// Two names of one value.
		got, problem := refactor(t, env, "k.go", `switch`, "refactor.rewrite.fillSwitch", "")
		if text := got["k.go"]; !strings.Contains(text, "case reflect.Pointer:") || strings.Contains(text, "reflect.Ptr") {
			t.Errorf("%s%s", problem, text)
		}
	})
}
