// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"fmt"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestConvert(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import (
	"context"
	"fmt"
)

type Box struct {
	Count int
	name  string
	Size  int
	Tag   string ` + "`json:\"tag\"`" + `
}

type outer struct{ Box }

func Total(b *Box, price int, more ...int) int {
	return b.Count*price + len(more)
}

func byValue(b Box) string { return b.name }

func (b *Box) Rename(prefix, to string) {
	b.name = prefix + to
}

func Order(ctx context.Context, item string, count int, price float64, notes ...string) string {
	return fmt.Sprint(ctx, item, count, price, notes)
}

func limit(n int) int {
	for i := 0; i < 10*len("ab"); i++ {
		n += i
	}
	return n + 1
}

func value() func(string, int) { return pair }

func pair(a string, n int) {}

func (b *Box) String() string { return b.name }

func all() {
	b := Box{Count: 2}
	Total(&b, 3, 4, 5)
	f := Total
	f(nil, 1)
	Total(nil, 1)
	byValue(b)
	p := &b
	byValue(*p)
	o := outer{b}
	o.Rename("a", "b")
	p.Rename("a", "b")
	(*Box).Rename(p, "x", "y")
	Order(context.Background(), "x", 1, 2, "n", "m")
	limit(2)
	pair("", 1)
	fmt.Println(p)
}
-- use/u.go --
package use

import "example.com/m"

func Use() int {
	b := &m.Box{}
	b.Count = 3
	b.Count++
	b.Count *= 2 + 1
	m.Total(b, b.Count)
	m.Order(nil, next(), b.Count, 1)
	_ = &b.Size
	return b.Count
}

func next() string { return "" }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		for _, test := range []struct{ at, op, param, file, want string }{
			{`func ()Total`, "refactor.rewrite.toMethod", "", "a.go", "func (b *Box) Total(price int, more ...int) int {"},
			{`func ()Total`, "refactor.rewrite.toMethod", "", "a.go", "\tb.Total(3, 4, 5)\n\tf := (*Box).Total\n\tf(nil, 1)\n\t(*Box)(nil).Total(1)"},
			{`func ()Total`, "refactor.rewrite.toMethod", "", "use/u.go", "\tb.Total(b.Count)"},
			{`func ()byValue`, "refactor.rewrite.toMethod", "", "a.go", "\tb.byValue()\n\tp := &b\n\tp.byValue()"},
			{`\) ()Rename`, "refactor.rewrite.toFunction", "", "a.go", "func Rename(b *Box, prefix, to string) {"},
			{`\) ()Rename`, "refactor.rewrite.toFunction", "", "a.go", "\tRename(&o.Box, \"a\", \"b\")\n\tRename(p, \"a\", \"b\")\n\tRename(p, \"x\", \"y\")"},
			{`\) ()String`, "refactor.rewrite.toFunction", "", "a.go", "belongs to an interface outside this project"},
			{`func ()Order`, "refactor.rewrite.parameterStruct", "OrderOptions: count, price", "a.go", "type OrderOptions struct {\n\tCount int\n\tPrice float64\n}"},
			{`func ()Order`, "refactor.rewrite.parameterStruct", "OrderOptions: count, price", "a.go", "func Order(ctx context.Context, item string, opts OrderOptions, notes ...string) string {\n\treturn fmt.Sprint(ctx, item, opts.Count, opts.Price, notes)"},
			{`func ()Order`, "refactor.rewrite.parameterStruct", "OrderOptions: count, price", "a.go", "Order(context.Background(), \"x\", OrderOptions{Count: 1, Price: 2}, \"n\", \"m\")"},
			{`func ()Order`, "refactor.rewrite.parameterStruct", "OrderOptions", "use/u.go", "m.Order(nil, m.OrderOptions{Item: next(), Count: b.Count, Price: 1})"},
			{`func ()pair`, "refactor.rewrite.parameterStruct", "pairOptions", "a.go", "uses `pair` as a value"},
			{`	()Count`, "refactor.rewrite.encapsulate", "Count, SetCount", "a.go", "func (b *Box) SetCount(count int) { b.count = count }"},
			{`	()Count`, "refactor.rewrite.encapsulate", "Count, SetCount", "a.go", "b := Box{count: 2}"},
			{`	()Count`, "refactor.rewrite.encapsulate", "Count, SetCount", "use/u.go", "\tb.SetCount(3)\n\tb.SetCount(b.Count() + 1)\n\tb.SetCount(b.Count() * (2 + 1))\n\tm.Total(b, b.Count())"},
			{`	()Count`, "refactor.rewrite.encapsulate", "Count", "a.go", "sets the field, so it needs a method for that"},
			{`	()Size`, "refactor.rewrite.encapsulate", "Size, SetSize", "a.go", "takes the address of the field"},
			{`	()name`, "refactor.rewrite.encapsulate", "Name", "a.go", "// Name returns the name.\nfunc (b *Box) Name() string { return b.name }"},
			{`i < (10\*len\("ab"\))`, "refactor.extract.parameter", "max", "a.go", "func limit(n int, max int) int {\n\tfor i := 0; i < max; i++ {"},
			{`i < (10\*len\("ab"\))`, "refactor.extract.parameter", "max", "a.go", "limit(2, 10*len(\"ab\"))"},
			{`return (n \+ 1)`, "refactor.extract.parameter", "max", "a.go", "the value depends on `n`"},
		} {
			got, problem := refactor(t, env, "a.go", test.at, test.op, test.param)
			if !strings.Contains(got[test.file], test.want) && !strings.Contains(problem, test.want) {
				t.Errorf("%s %s %s: %s\n%s", test.at, test.op, test.param, problem, got[test.file])
			}
		}
	})
}

func TestModuleFiles(t *testing.T) {
	const files = `
-- go.work --
go 1.26

use (
	./a
	./b
)
-- a/go.mod --
module example.com/a

go 1.26

require example.com/b v1.0.0 // indirect

replace example.com/b => ../b

tool example.com/a/cmd
-- a/cmd/main.go --
package main

func main() {}
-- b/go.mod --
module example.com/b

go 1.26
-- b/b.go --
package b
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		for _, test := range []struct{ file, at, want string }{
			{"go.work", `\./()b`, "b/go.mod"},
			{"a/go.mod", `require ()example`, "b/go.mod"},
			{"a/go.mod", `replace ()example`, "b/go.mod"},
			{"a/go.mod", `=> \.\./()b`, "b/go.mod"},
			{"a/go.mod", `module ()example`, "a/go.mod"},
			{"a/go.mod", `tool ()example`, "a/cmd/main.go"},
		} {
			env.OpenFile(test.file)
			if got := env.Sandbox.Workdir.URIToPath(env.FirstDefinition(env.RegexpSearch(test.file, test.at)).URI); got != test.want {
				t.Errorf("%s %s: got %s, want %s", test.file, test.at, got, test.want)
			}
		}
		var got []string
		list, err := env.Editor.Server.DocumentSymbol(env.Ctx, &protocol.DocumentSymbolParams{TextDocument: env.Editor.TextDocumentIdentifier("a/go.mod")})
		if err != nil {
			t.Fatal(err)
		}
		for _, s := range list {
			s := s.(map[string]any)
			got = append(got, fmt.Sprintf("%s: %s", s["name"], s["detail"]))
		}
		if got, want := strings.Join(got, "\n"), `example.com/a: module
1.26: go
example.com/b: require v1.0.0 // indirect
example.com/b: replace by ../b
example.com/a/cmd: tool`; got != want {
			t.Errorf("got\n%s\nwant\n%s", got, want)
		}
	})
}
