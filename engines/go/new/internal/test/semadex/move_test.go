// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"maps"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

const toMove = `
-- go.mod --
module example.com/m

go 1.26

require example.com/n v0.0.0

replace example.com/n => ./store/n
-- store/n/go.mod --
module example.com/m/store/n

go 1.26
-- store/n/n.go --
package n
-- store/store.go --
// Package store keeps things.
package store

import "example.com/m/store/disk"

// Get gets.
func Get() int { return disk.Read() }

type Item struct{ N int }

func fresh() Item { return Item{limit} }
-- store/other.go --
// Copyright someone.

package store

import "strings"

// About limits.

// limit is the most.
const limit = 3

// Between the two.

// Up is loud.
func Up(s string) string { return strings.ToUpper(s) + low() }

func low() string { return "" }
-- store/store_test.go --
package store_test

import (
	"testing"

	"example.com/m/store"
)

func TestGet(t *testing.T) { store.Get() }
-- store/disk/disk.go --
package disk

func Read() int { return 1 }
-- store/disk/plain.go --
package disk

func Plain() int { return Read() }
-- main.go --
package main

import (
	"fmt"

	"example.com/m/store"
	d "example.com/m/store/disk"
)

func main() { fmt.Println(store.Get(), store.Up("a"), d.Read(), d.Plain()) }
-- main_windows.go --
package main

import "example.com/m/store"

func other() { store.Get(); store.Wide() }
-- pair/a.go --
package pair

func A() { B() }
-- pair/b.go --
package pair

func B() { A() }
-- nest/nest.go --
package nest

import _ "example.com/m/nest/internal/egg"
-- nest/internal/egg/egg.go --
package egg
-- store/wide.go --
package store

func Wide() {}
`

func TestMove(t *testing.T) {
	WithOptions(options()).Run(t, toMove, func(t *testing.T, env *Env) {
		env.OpenFile("main.go")
		move := func(from, to string) (map[string]string, string) {
			edit, err := env.Editor.Server.WillRenameFiles(env.Ctx, &protocol.RenameFilesParams{Files: []protocol.FileRename{{
				OldURI: env.Sandbox.Workdir.URI(from), NewURI: env.Sandbox.Workdir.URI(to),
			}}})
			if err != nil {
				return nil, err.Error()
			}
			out := make(map[string]string)
			for _, c := range edit.DocumentChanges {
				uri := c.TextDocumentEdit.TextDocument.URI
				path := env.Sandbox.Workdir.URIToPath(uri)
				after, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, []byte(env.ReadWorkspaceFile(path))), protocol.AsTextEdits(c.TextDocumentEdit.Edits))
				if err != nil {
					t.Fatal(err)
				}
				out[path] = string(after)
			}
			return out, ""
		}
		for _, test := range []struct {
			from, to string
			want     map[string][]string // file -> what it then has
			refused  string
		}{
			{from: "store", to: "internal/shop", want: map[string][]string{
				"go.mod":              {"example.com/n => ./internal/shop/n"},
				"main.go":             {`"example.com/m/internal/shop"`, `d "example.com/m/internal/shop/disk"`, "shop.Get(), shop.Up"},
				"main_windows.go":     {`import store "example.com/m/internal/shop"`, "store.Get()"},
				"store/store.go":      {"// Package shop keeps", "package shop\n", `"example.com/m/internal/shop/disk"`},
				"store/other.go":      {"package shop\n"},
				"store/wide.go":       {"package shop\n"},
				"store/store_test.go": {"package shop_test", "shop.Get()"},
			}},
			{from: "store/disk", to: "store/flash-disk", want: map[string][]string{
				"main.go": {`d "example.com/m/store/flash-disk"`}, "store/store.go": {`"example.com/m/store/flash-disk"`, "disk.Read()"},
			}},
			{from: "store/n", to: "n", want: map[string][]string{"go.mod": {"=> ./n\n"}}},
			{from: "store/disk", to: "store/n/disk", refused: "would belong to the module"},
			{from: "store/other.go", to: "store/another.go", want: map[string][]string{}},
			{from: "store/other.go", to: "store/other_test.go", refused: "undefined: "},
			{from: "store/disk/disk.go", to: "store/disk/disk_windows.go", refused: "undefined: "},
			{from: "store/store_test.go", to: "check/store_test.go", want: map[string][]string{"store/store_test.go": {"package check_test"}}},
			{from: "pair/a.go", to: "one/a.go", refused: "import each other"},
			{from: "store/disk", to: "testdata/disk", refused: "go leaves out"},
			{from: "nest", to: "nested", want: map[string][]string{"nest/nest.go": {"package nested", `"example.com/m/nested/internal/egg"`}}},
			{from: "store/wide.go", to: "wide/wide.go", want: map[string][]string{
				"store/wide.go": {"package wide\n"}, "main_windows.go": {"store.Get(); wide.Wide()", `"example.com/m/wide"`},
			}},
			{from: "store/other.go", to: "text/other.go", refused: "limit"},
			{from: "store/disk/plain.go", to: "plain/plain.go", want: map[string][]string{
				"main.go":             {`"example.com/m/plain"`, "plain.Plain()"},
				"store/disk/plain.go": {"package plain\n", `"example.com/m/store/disk"`, "return disk.Read()"},
			}},
			{from: "store/disk/disk.go", to: "store/disk.go", want: map[string][]string{
				"main.go":             {"store.Get(), store.Up(\"a\"), store.Read(), d.Plain()"},
				"store/disk/disk.go":  {"package store\n"},
				"store/disk/plain.go": {`import "example.com/m/store"`, "return store.Read()"},
				"store/store.go":      {"{ return Read() }"},
			}},
		} {
			got, refused := move(test.from, test.to)
			if test.refused != "" || refused != "" {
				if test.refused == "" || !strings.Contains(refused, test.refused) {
					t.Errorf("%s to %s: refused with %q, want %q", test.from, test.to, refused, test.refused)
				}
				continue
			}
			for path, parts := range test.want {
				for _, part := range parts {
					if !strings.Contains(got[path], part) {
						t.Errorf("%s to %s: %s lacks %q:\n%s", test.from, test.to, path, part, got[path])
					}
				}
			}
			maps.DeleteFunc(got, func(path, _ string) bool { return test.want[path] != nil })
			if len(got) > 0 {
				t.Errorf("%s to %s: also changes %v", test.from, test.to, got)
			}
		}
	})
}
