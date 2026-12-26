// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"strings"
	"testing"

	. "golang.org/x/tools/gopls/internal/test/integration"
)

func TestLogic(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import "fmt"

var verbose bool

// IsReady tells whether it is.
func IsReady(n int, f float64) bool {
	if n == 0 {
		return true
	}
	if f < 2 {
		return f < 3
	}
	if n > 5 {
		return !IsReady(n-1, f)
	}
	if n > 4 {
		return IsReady(n-1, f)
	}
	return n > 3
}

func named() (ok bool) {
	ok = true
	return
}

func value() bool { return true }

var hook = value

func use(s string, k int) int {
	done := false
	for !done {
		if !(IsReady(3, 4)) {
			done = true
		}
		done = done || k > 3
	}
	IsReady(1, 1)
	verbose = !verbose
	fmt.Println(done, verbose)
	if s == "a" { // first
		return 1
	} else if s == "b" || s == "c" {
		// two
		return 2
	} else {
		fmt.Println(s)
	}
	if n := k; n > 3 {
		return 1
	} else if s == "" {
		return 2
	}
	for {
		if k == 1 {
			break
		} else if k == 2 {
			k++
		}
		switch k {
		case 3:
			break
		}
	}
	switch s {
	case "a", "b": // ab
		return 1
	case "c":
	default:
		return 3
	}
	switch x := k + 1; {
	case x > 2, x < 0:
		return 5
	}
	switch value() {
	case true:
	}
	if k > 1 || k < 0 {
		// why
		if s != "" {
			return 4
		}
	}
	if k > 2 || k < 0 {
		if s != "" {
			return 4 // four
		}
	}
	if done && s == "x" && k == 3 {
		return 5
	}
	return 0
}
-- use/u.go --
package use

import "example.com/m"

func Use() bool { return m.IsReady(1, 2) && !m.IsReady(2, 3) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		for _, test := range []struct{ at, op, param, file, want string }{
			{`var ()verbose`, "invertBoolean", "quiet", "a.go", "var quiet bool = true"},
			{`var ()verbose`, "invertBoolean", "quiet", "a.go", "\tquiet = !quiet\n\tfmt.Println(done, !quiet)"},
			{`func ()IsReady`, "invertBoolean", "IsNotReady", "a.go", "// IsNotReady tells whether it is.\nfunc IsNotReady("},
			{`func ()IsReady`, "invertBoolean", "IsNotReady", "a.go", "\t\treturn !(f < 3)\n"},
			{`func ()IsReady`, "invertBoolean", "IsNotReady", "a.go", "\t\treturn !IsNotReady(n-1, f)\n\t}\n\tif n > 4 {\n\t\treturn IsNotReady(n-1, f)\n\t}\n\treturn n <= 3\n"},
			{`func ()IsReady`, "invertBoolean", "IsNotReady", "use/u.go", "return !m.IsNotReady(1, 2) && m.IsNotReady(2, 3)"},
			{`func ()IsReady`, "invertBoolean", "value", "a.go", "differ in whether other packages see them"},
			{`func ()named`, "invertBoolean", "failed", "a.go", "doesn't say what it returns"},
			{`func ()value`, "invertBoolean", "notValue", "a.go", "as a value"},
			{`()done := false`, "invertBoolean", "going", "a.go", "\tgoing := true\n\tfor going {"},
			{`()done := false`, "invertBoolean", "going", "a.go", "\tgoing = !(!going || k > 3)\n"},
			{`()done := false`, "invertBoolean", "k", "a.go", "means something else"},
			{`()if s == "a"`, "ifToSwitch", "", "a.go", "\tswitch s {\n\tcase \"a\": // first\n\t\treturn 1\n\tcase \"b\", \"c\":\n\t\t// two\n\t\treturn 2\n\tdefault:\n\t\tfmt.Println(s)\n\t}\n"},
			{`()if n := k`, "ifToSwitch", "", "a.go", "\tswitch n := k; {\n\tcase n > 3:\n\t\treturn 1\n\tcase s == \"\":\n"},
			{`()if k == 1`, "ifToSwitch", "", "a.go", "would then leave only the switch"},
			{`()switch k`, "switchToIf", "", "a.go", "leaves the switch"},
			{`()switch s`, "switchToIf", "", "a.go", "\tif s == \"a\" || s == \"b\" { // ab\n\t\treturn 1\n\t} else if s == \"c\" {\n\t} else {\n\t\treturn 3\n\t}\n"},
			{`()switch x`, "switchToIf", "", "a.go", "\tif x := k + 1; x > 2 || x < 0 {\n"},
			{`()switch value`, "switchToIf", "", "a.go", "would run once for each case"},
			{`()if k > 1`, "mergeIf", "", "a.go", "would be lost"},
			{`()if k > 2`, "mergeIf", "", "a.go", "\tif (k > 2 || k < 0) && s != \"\" {\n\t\treturn 4 // four\n\t}\n"},
			{`()if done && s`, "splitIf", "", "a.go", "\tif done && s == \"x\" {\n\t\tif k == 3 {\n\t\t\treturn 5\n\t\t}\n\t}\n"},
		} {
			got, problem := refactor(t, env, "a.go", test.at, "refactor.rewrite."+test.op, test.param)
			if !strings.Contains(got[test.file], test.want) && !strings.Contains(problem, test.want) {
				t.Errorf("%s %s %s: %s\n%s", test.at, test.op, test.param, problem, got[test.file])
			}
		}
	})
}
