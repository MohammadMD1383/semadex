// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

const program = `
-- go.mod --
module example.com/m

go 1.26
-- main.go --
package main

import (
	"fmt"
	"os"

	"example.com/m/api"
	_ "example.com/m/internal/plugin"
	"example.com/m/internal/shop"
)

func main() {
	fmt.Println(shop.New(), shop.Red, api.Version)
	shop.Page.Execute(os.Stdout, shop.New())
}

func left() { right() }

func right() { left() }
-- api/api.go --
package api

const Version = 1

// Others may call it.
func Public() {}

type Client struct{}

func (Client) Do() {}

func private() {}
-- internal/shop/shop.go --
package shop

import "html/template"

type Cart struct{ total int }

func New() *Cart { return &Cart{} }

// Called by fmt.
func (c *Cart) String() string { return format(c.total) }

func format(n int) string { return "" }

// Called by the template.
func (c *Cart) Total() int { return c.total }

func (c *Cart) Forgotten() {}

var Page = template.Must(template.New("").Parse("{{.Total}}"))

const (
	Red = iota
	Green
)

const Alone = 1

func OnlyTested() int { return helper() }

func helper() int { return 1 }

func onWindows() {}

type Shape interface{ Area() int }

type Square struct{}

func (Square) Area() int { return side() }

func side() int { return 2 }

func Measure(s Shape) int { return s.Area() }
-- internal/shop/shop_windows.go --
package shop

func init() { onWindows() }
-- internal/shop/shop_test.go --
package shop

import "testing"

func TestTested(t *testing.T) { OnlyTested() }

func TestSquare(t *testing.T) { Measure(Square{}) }

func TestCart(t *testing.T) { New() }

func unusedHelper() {}
-- internal/shop/out_test.go --
package shop_test

import (
	"testing"

	"example.com/m/internal/shop"
)

func TestOutside(t *testing.T) { shop.OnlyTested() }
-- internal/plugin/plugin.go --
package plugin

var registered = register("a")

func register(name string) int { return add(name) }

func add(name string) int { return len(name) }
-- internal/plugin/plugin_test.go --
package plugin

import "testing"

func TestNothing(t *testing.T) {}
-- internal/plugin/testdata/a.txt --
a
-- README.md --
Hello
`

func TestTasks(t *testing.T) {
	WithOptions(options()).Run(t, program, func(t *testing.T, env *Env) {
		for _, test := range []struct{ task, args, want string }{
			{"unused", "", `Nothing uses (6):
  main.go:17 func left
  main.go:19 func right
  api/api.go:12 func private
  internal/shop/shop.go:17 method Cart.Forgotten
  internal/shop/shop.go:26 const Alone
  internal/shop/shop_test.go:11 func unusedHelper
Only tests use (6):
  internal/shop/shop.go:28 func OnlyTested
  internal/shop/shop.go:30 func helper
  internal/shop/shop.go:34 type Shape
  internal/shop/shop.go:36 type Square
  internal/shop/shop.go:40 func side
  internal/shop/shop.go:42 func Measure
2 exported names are unused here, but other modules can use them; --public lists them.
Not seen: names found at run time through reflection, and what is declared only for other systems or build tags.
`},
			{"unused", "api --public", `Nothing uses (3):
  api/api.go:6 func Public
  api/api.go:8 type Client
  api/api.go:12 func private
Not seen: names found at run time through reflection, and what is declared only for other systems or build tags.
`},
			{"affected-tests", "internal/plugin/plugin.go", `1 test of 5 can notice 1 file:
  go test ./internal/plugin
`},
			{"affected-tests", "internal/plugin/testdata/a.txt README.md", `1 test of 5 can notice 2 files:
  go test ./internal/plugin
No test is known to read: README.md
`},
			{"affected-tests", "internal/shop/out_test.go", `1 test of 5 can notice 1 file:
  go test ./internal/shop -run '^(TestOutside)$'
`},
			{"affected-tests", "internal/shop/shop.go:28", `2 tests of 5 can notice 1 file:
  go test ./internal/shop -run '^(TestOutside|TestTested)$'
`},
			{"affected-tests", "go.mod", `5 tests of 5 can notice 1 file:
  go test ./internal/plugin ./internal/shop
Dependencies can change every test: go.mod
`},
		} {
			var got struct {
				OK   bool
				Text string
			}
			params := map[string]any{"task": test.task, "args": strings.Fields(test.args), "cwd": env.Sandbox.Workdir.RootURI().Path()}
			if err := env.Editor.SemadexCall(env.Ctx, "semadex/task", params, &got); err != nil {
				t.Errorf("%s %s: %v", test.task, test.args, err)
			} else if got.Text != test.want {
				t.Errorf("%s %s: got\n%s\nwant\n%s", test.task, test.args, got.Text, test.want)
			}
		}
	})
}
