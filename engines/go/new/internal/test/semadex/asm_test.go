// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

const withAsm = `
-- go.mod --
module example.com/m

go 1.26
-- fast/fast.go --
package fast

import _ "unsafe"

// Add adds.
func Add(a, b int) int

func AddAll() int { return Add(1, 2) }

func gone(n int) int

const Limit = 4

type Pair struct{ left, right int }

var Table [4]int

//go:linkname hidden
func hidden() {}
-- fast/fast_amd64.s --
#include "textflag.h"
#include "go_asm.h"

// func Add(a, b int) int
TEXT ·Add(SB), NOSPLIT, $0-24
	MOVQ a+0(FP), AX
	ADDQ b+8(FP),AX
	MOVQ $const_Limit, CX
	MOVQ Pair_left(BX), CX
	MOVQ CX,·Table(SB)
	MOVQ AX, ret+16(FP)
	CALL ·AddAll(SB)
	CALL Add<>(SB)
	CALL ·Add<>(SB)
	RET
-- fast/fast_arm64.s --
TEXT ·Add<ABIInternal>(SB), $0-24
	MOVD a+0(FP), R0
	RET
-- other/other.go --
package other

import (
	_ "unsafe"

	_ "example.com/m/fast"
)

//go:linkname steal example.com/m/fast.hidden
func steal()
-- other/other_amd64.s --
TEXT ·Other(SB), $0
	JMP example·com∕m∕fast·Add(SB)
`

func TestAssembly(t *testing.T) {
	WithOptions(options()).Run(t, withAsm, func(t *testing.T, env *Env) {
		env.OpenFile("fast/fast.go")
		apply := func(edit *protocol.WorkspaceEdit, err error) (map[string]string, string) {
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
		const amd64, arm64 = "fast/fast_amd64.s", "fast/fast_arm64.s"
		for _, test := range []struct {
			at, name string
			want     map[string][]string
			refused  string
		}{
			{at: `func ()Add\(`, name: "Plus", want: map[string][]string{
				amd64: {"// func Plus(a", "TEXT ·Plus(SB)", "·AddAll(SB)", "CALL Add<>(SB)", "CALL ·Add<>(SB)"}, arm64: {"·Plus<ABIInternal>"},
				"other/other_amd64.s": {"example·com∕m∕fast·Plus(SB)"}, "fast/fast.go": {"return Plus(1, 2)"},
			}},
			{at: `return ()Add`, name: "Plus", want: map[string][]string{amd64: {"TEXT ·Plus(SB)"}}},
			{at: `()a, b`, name: "x", want: map[string][]string{amd64: {"MOVQ x+0(FP), AX"}, arm64: {"MOVD x+0(FP)"}}},
			{at: `()AddAll`, name: "All", want: map[string][]string{amd64: {"CALL ·All(SB)", "TEXT ·Add(SB)"}}},
			{at: `()Limit`, name: "Max", want: map[string][]string{amd64: {"$const_Max,"}}},
			{at: `()Pair`, name: "Two", want: map[string][]string{amd64: {"Two_left(BX)"}}},
			{at: `()left`, name: "first", want: map[string][]string{amd64: {"Pair_first(BX)"}}},
			{at: `()Table`, name: "Sums", want: map[string][]string{amd64: {"CX,·Sums(SB)"}}},
			{at: `func ()hidden`, name: "secret", want: map[string][]string{
				"fast/fast.go": {"//go:linkname secret\n"}, "other/other.go": {"steal example.com/m/fast.secret\n"},
			}},
			{at: `()gone`, name: "away", refused: "no assembly file here has `TEXT ·gone`"},
		} {
			loc := env.RegexpSearch("fast/fast.go", test.at)
			got, refused := apply(env.Editor.Server.Rename(env.Ctx, &protocol.RenameParams{
				TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(loc), NewName: test.name,
			}))
			if test.refused == "" && refused != "" || !strings.Contains(refused, test.refused) {
				t.Errorf("%s to %s: refused with %q, want %q", test.at, test.name, refused, test.refused)
			}
			for path, parts := range test.want {
				for _, part := range parts {
					if !strings.Contains(got[path], part) {
						t.Errorf("%s to %s: %s lacks %q:\n%s", test.at, test.name, path, part, got[path])
					}
				}
			}
		}
		env.OpenFile(amd64)
		for at, want := range map[string]string{`TEXT ·()Add`: "", `·()Table`: "", `CALL ()Add<>`: "not declared in Go"} {
			loc := env.RegexpSearch(amd64, at)
			got, refused := apply(env.Editor.Server.Rename(env.Ctx, &protocol.RenameParams{
				TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(loc), NewName: "New",
			}))
			if !strings.Contains(refused, want) || want == "" && (refused != "" || !strings.Contains(got["fast/fast.go"], "New")) {
				t.Errorf("from assembly, %s: %q %v", at, refused, got)
			}
		}
		if _, err := env.Editor.Server.PrepareRename(env.Ctx, &protocol.PrepareRenameParams{
			TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(env.RegexpSearch(amd64, `TEXT ·()Add`)),
		}); err != nil {
			t.Error(err)
		}
		move := func(from, to string) (map[string]string, string) {
			return apply(env.Editor.Server.WillRenameFiles(env.Ctx, &protocol.RenameFilesParams{Files: []protocol.FileRename{{
				OldURI: env.Sandbox.Workdir.URI(from), NewURI: env.Sandbox.Workdir.URI(to),
			}}}))
		}
		got, refused := move("fast", "quick")
		if !strings.Contains(got["other/other_amd64.s"], "example·com∕m∕quick·Add(SB)") || !strings.Contains(got["other/other.go"], "example.com/m/quick.hidden") {
			t.Errorf("moving the folder: %q %v", refused, got)
		}
		if _, refused := move("fast/fast.go", "slow/fast.go"); !strings.Contains(refused, "is outside Go") {
			t.Errorf("moving the file: %q", refused)
		}
	})
}

func TestAssemblyPerProcessor(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- sum_amd64.go --
package m

func sum(a, b int) int

func half(n int) int
-- sum_arm64.go --
package m

func sum(a, b int) int
-- sum_windows.go --
package m

func half(n int) int
-- sum_amd64.s --
TEXT ·sum(SB), $0-24
	MOVQ a+0(FP), AX
	RET
TEXT ·half(SB), $0-16
	RET
-- sum_arm64.s --
TEXT ·sum(SB), $0-24
	MOVD a+0(FP), R0
	RET
`
	WithOptions(options(), EnvVars{"GOOS": "linux", "GOARCH": "amd64"}).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("sum_amd64.go")
		rename := func(at string) (string, error) {
			edit, err := env.Editor.Server.Rename(env.Ctx, &protocol.RenameParams{
				TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(env.RegexpSearch("sum_amd64.go", at)), NewName: "x",
			})
			if err != nil {
				return "", err
			}
			var names []string
			for _, c := range edit.DocumentChanges {
				names = append(names, env.Sandbox.Workdir.URIToPath(c.TextDocumentEdit.TextDocument.URI))
			}
			slices.Sort(names)
			return strings.Join(names, " "), nil
		}
		for _, at := range []string{`func ()sum`, `()a, b`} {
			if got, err := rename(at); err != nil || got != "sum_amd64.go sum_amd64.s" {
				t.Errorf("%s: changes %q, %v", at, got, err)
			}
		}
		if _, err := rename(`func ()half`); err == nil || !strings.Contains(err.Error(), "sum_amd64.s belongs to the `half` in sum_amd64.go and to the one in sum_windows.go") {
			t.Errorf("shared assembly: %v", err)
		}
	})
}
