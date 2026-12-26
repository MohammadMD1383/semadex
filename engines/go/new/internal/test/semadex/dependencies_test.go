// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestDependencies(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- main.go --
package main

import (
	"fmt"

	"example.com/m/shop"
	_ "example.com/m/shop/plugin"
)

func main() {
	c := shop.New()
	fmt.Println(c.Total(), c.Items)
}
-- shop/shop.go --
package shop

import "example.com/m/store/disk"

type Cart struct{ Items []string }

func New() *Cart { disk.Read(); return &Cart{} }

func (c *Cart) Total() int { return 1 }
-- shop/kind/kind.go --
package kind

const Red = 1
-- shop/plugin/plugin.go --
package plugin
-- shop/shop_test.go --
package shop_test

import (
	"testing"

	"example.com/m/shop"
	"example.com/m/shop/plugin2"
)

func Test(t *testing.T) { shop.New(); plugin2.X() }
-- shop/plugin2/p.go --
package plugin2

import "example.com/m/shop"

func X() { shop.New() }
-- store/disk/disk.go --
package disk

func Read() {}
-- store/mem/mem.go --
package mem

import "example.com/m/shop/kind"

const Blue = kind.Red + kind.Red
-- store/mem/mem_windows.go --
package mem

import "example.com/m/store/disk"

func init() { disk.Read() }
-- tools/go.mod --
module example.com/tools

go 1.26

require example.com/m v0.0.0

replace example.com/m => ../
-- tools/gen/gen.go --
package gen

import "example.com/m/store/disk"

func init() { disk.Read() }
`
	Run(t, files, func(t *testing.T, env *Env) {
		for _, tt := range []struct{ args, want string }{
			{"", `
Packages:
  . -> shop  3 uses, first at main.go:11
  . -> shop/plugin  1 use, first at main.go:7
  shop -> shop/plugin2  1 use, only tests, first at shop/shop_test.go:10
  shop -> store/disk  1 use, first at shop/shop.go:7
  shop/plugin2 -> shop  1 use, first at shop/plugin2/p.go:5
  store/mem -> shop/kind  2 uses, first at store/mem/mem.go:5
  store/mem -> store/disk  1 use, first at store/mem/mem_windows.go:5
  tools/gen -> store/disk  1 use, first at tools/gen/gen.go:5

Folders that need each other:
  shop -> store -> shop  shop/shop.go:7, store/mem/mem.go:5`},
			{"--depth 1", `
Packages:
  . -> shop  4 uses, first at main.go:7
  shop -> store  1 use, first at shop/shop.go:7
  store -> shop  2 uses, first at store/mem/mem.go:5
  tools -> store  1 use, first at tools/gen/gen.go:5

Folders that need each other:
  shop -> store -> shop  shop/shop.go:7, store/mem/mem.go:5`},
			{"example.com/m/shop", `
It uses:
  store/disk  1 use, first at shop/shop.go:7

It is used by:
  .  4 uses, first at main.go:7
  store/mem  2 uses, first at store/mem/mem.go:5

It uses from outside of the project:
  testing  1 use, only tests, first at shop/shop_test.go:10

Folders that need each other:
  shop -> store -> shop  shop/shop.go:7, store/mem/mem.go:5`},
			{"disk", `
It uses:
  nothing else in the project

It is used by:
  shop  1 use, first at shop/shop.go:7
  store/mem  1 use, first at store/mem/mem_windows.go:5
  tools/gen  1 use, first at tools/gen/gen.go:5

It uses from outside of the project:
  nothing

Folders that need each other:
  shop -> store -> shop  shop/shop.go:7, store/mem/mem.go:5`},
			{"--cycles", `
Folders that need each other:
  shop -> store -> shop  shop/shop.go:7, store/mem/mem.go:5`},
			{"main.go --cycles", `Nothing here is part of a circle.`},
			{"nowhere", `nowhere is no package or file of this project`},
		} {
			if got, want := shapeText(t, env, "dependencies", strings.Fields(tt.args)...), strings.TrimSpace(tt.want); got != want {
				t.Errorf("%q: got\n%s\nwant\n%s", tt.args, got, want)
			}
		}
	})
}
