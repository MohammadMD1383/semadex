// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"regexp"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

// Where the rest of a line is not written yet, the next lines are no part of it.
func TestCompleteUnfinishedLine(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package a

import (
	"bytes"
	"net/http"
)

type node struct{ children []*node }

func f(n *node, code int) int {
	// here
	return code
}

func later(n int) int { return n }
`
	Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		src := env.BufferText("a.go")
		for line, want := range map[string]string{
			"if len(n.":                       "children",
			"buf := new(bytes.":               "Buffer",
			"code =":                          "later",
			"code = later(code) + ":           "later",
			"if code > 1 || (code < http.":    "StatusOK",
			"for _, x := range n.":            "children",
			"_ = []int{code, ":                "later",
			"_ = map[string]int{\"a\": later": "later",
			"_ = n.":                          "children",
		} {
			env.SetBufferContent("a.go", strings.Replace(src, "// here", line, 1))
			items := env.Completion(env.RegexpSearch("a.go", `\n\t`+regexp.QuoteMeta(line)+`()\n`))
			if !slices.ContainsFunc(items.Items, func(i protocol.CompletionItem) bool { return i.Label == want }) {
				t.Errorf("%s: no %s among %d", line, want, len(items.Items))
			}
		}
	})
}
