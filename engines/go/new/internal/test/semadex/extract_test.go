package semadex

import (
	"fmt"
	"os/exec"
	"regexp"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

// The program does the same after each marked part has become a function of its own.
func TestExtractedDoesTheSame(t *testing.T) {
	const program = `package main

import (
	"encoding/json"
	"fmt"
	"strings"
	"sync"
)

type point struct{ x, y int }

func (p *point) move() { p.x++ }

// A loop comes back to what the selection changed.
func rounds() (out []int) {
	n := 0
	for {
		//<
		if n > 3 {
			break
		}
		n++
		//>
	}
	return []int{n}
}

func rounds2() int {
	n, last := 0, 0
	for i := 0; i < 9; i++ {
		//<
		n += i
		if n > 9 {
			last = n
			break
		}
		if i%2 == 0 {
			continue
		}
		i++
		//>
		n++
	}
	return n*100 + last
}

// Parts of a variable, and what its address is given to.
func parts() string {
	var p point
	var a [3]int
	var q struct{ X int }
	//<
	p.x = 2
	p.move()
	a[1] = 5
	_ = json.Unmarshal([]byte("{\"X\": 7}"), &q)
	//>
	return fmt.Sprint(p, a, q)
}

func over() int {
	var i int
	//<
	for i = range 5 {
		if i == 3 {
			break
		}
	}
	//>
	return i
}

// The function that comes last sees the result.
func named() (n int) {
	defer func() { n *= 2 }()
	//<
	n = 4
	if n > 3 {
		return n + 1
	}
	//>
	return 1
}

func bare() (n int, err error) {
	//<
	n = 4
	//>
	return
}

func before() int {
	n := 1
	get := func() int { return n }
	//<
	n = 7
	//>
	return get()
}

func shares() int {
	n := 1
	inc := func() { n++ }
	//< shares ` + "`n`" + `
	inc()
	n *= 2
	//>
	return n
}

func goesOn() int {
	n := 1
	var wg sync.WaitGroup
	//< must not be copied
	wg.Go(func() { n = 5 })
	//>
	wg.Wait()
	return n
}

func builder() string {
	var b strings.Builder
	b.WriteString("a")
	//< must not be copied
	b.WriteString("b")
	//>
	return b.String()
}

type queue[T any, K comparable] struct {
	items []T
	seen  map[K]bool
}

// The new function has the type parameters it needs, given in the call where nothing else tells them.
func (q *queue[T, K]) last(n int) (out T) {
	//<
	var none T
	if n > len(q.items) {
		return none
	}
	//>
	return q.items[len(q.items)-n]
}

func empty[S ~[]E, E, V any](n int, _ V) int {
	total := n
	//<
	list := make(S, 0, n)
	for range n {
		var e E
		list = append(list, e)
	}
	total += len(list)
	//>
	return total
}

func isLast[T interface{ ~int | ~int64 }](n T, list []T) bool {
	//<
	n++
	//>
	return n == list[len(list)-1]
}

func constants() string {
	const third, r, name, n = 1.0 / 3, 'a', "x\\y", 4
	var a [n]int
	//<
	b := [n]int{1}
	a = b
	s := fmt.Sprintf("%T %v %T %v", third*3, third*3 == 1, r, r) + name
	//>
	return fmt.Sprint(s, a)
}

func most[E int | string](list []E) E {
	best := list[0]
	//<
	for _, e := range list {
		best = max(best, e)
	}
	//>
	return best
}

func main() {
	fmt.Println((&queue[int, string]{items: []int{1, 2}}).last(1), empty[[]string](3, 1), most([]string{"a", "c", "b"}), isLast(1, []int{2}), constants())
	fmt.Println(rounds(), rounds2(), parts(), over(), named(), before(), shares(), goesOn(), builder())
	fmt.Println(bare())
}
`
	WithOptions(options()).Run(t, "-- go.mod --\nmodule example.com/m\n\ngo 1.26\n-- main.go --\n"+program, func(t *testing.T, env *Env) {
		run := func() string {
			cmd := exec.Command("go", "run", ".")
			cmd.Dir = env.Sandbox.Workdir.RootURI().Path()
			out, err := cmd.CombinedOutput()
			return fmt.Sprint(string(out), err)
		}
		want := run()
		env.OpenFile("main.go")
		for _, m := range regexp.MustCompile(`(?s)//<([^\n]*)\n(.*?)\n\t+//>`).FindAllStringSubmatchIndex(program, -1) {
			refused, name := strings.TrimSpace(program[m[2]:m[3]]), program[:m[0]]
			name = name[strings.LastIndex(name, "\nfunc ")+1:]
			name = name[:strings.Index(name, "{")]
			mapper := protocol.NewMapper(env.Sandbox.Workdir.URI("main.go"), []byte(program))
			rng, err := mapper.OffsetRange(m[4], m[5])
			if err != nil {
				t.Fatal(err)
			}
			actions, err := env.Editor.Server.CodeAction(env.Ctx, &protocol.CodeActionParams{
				TextDocument: env.Editor.TextDocumentIdentifier("main.go"),
				Range:        rng,
				Context:      protocol.CodeActionContext{Only: []protocol.CodeActionKind{"refactor.extract.function"}},
			})
			if err != nil || len(actions) != 1 {
				t.Fatal(name, err, len(actions))
			}
			action, err := env.Editor.Server.ResolveCodeAction(env.Ctx, &actions[0])
			if err != nil || refused != "" {
				if refused == "" || !strings.Contains(fmt.Sprint(err), refused) {
					t.Errorf("%s: %v, want %q", name, err, refused)
				}
				continue
			}
			env.ApplyCodeAction(*action)
			env.SaveBuffer("main.go")
			if got := run(); got != want {
				t.Errorf("%s: %s\nwant %s\n%s", name, got, want, env.BufferText("main.go"))
			}
			env.SetBufferContent("main.go", program)
			env.SaveBuffer("main.go")
		}
	})
}

// What replaces a name or a call means the same in its new place, and a value is not taken from before
// a change.
func TestInlineAndExtractInPlace(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

func g(n, k int) int { return n - k }

func sum(a, b string) string { return a + b }

func one(i, j int) int {
	x := i - j
	return i - x
}

func two(i, j int) int { return i - g(i, j) }

func three(a string) string { return a + sum(a, a) }

func show(n, k int) { println(n - k) }

func four(list []int) {
	i := 0
	for i < 3 {
		defer show(i, 2)
		i++
	}
	go show(len(list), 1)
	defer show(3, 1)
}

func five(want int) int {
	if want, got := 3, 4; want == got {
		return want
	}
	if want = 5; want+1 == 3 {
		return 1
	}
	return want*2 + 1
}

func six(m map[int]int) int {
	a := len(m)
	delete(m, 1)
	return a + len(m)
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		before := env.BufferText("a.go")
		for _, c := range [][3]string{
			{"return i - (x)", "refactor.inline.variable", "return i - (i - j)"},
			{"i - (g).i, j", "refactor.inline.call", "return i - (i - j) }"},
			{"a . (sum).a, a", "refactor.inline.call", "return a + a + a }"},
			{"defer (show).i", "refactor.inline.call", "`defer` at line 21 works out `i` at once"},
			{"go (show).len", "refactor.inline.call", "`go` at line 24 works out `len(list)` at once"},
			{"defer (show).3", "refactor.inline.call", "defer func() { println(3 - 1) }()"},
			{"; (want.1) ", "refactor.extract.variable", "`want` changes at line 32"},
			{"return (want.2)", "refactor.extract.variable", "newVar := want * 2"},
			{"a := (len.m.)", "refactor.extract.variable-all", "`m` changes at line 40"},
		} {
			actions, err := env.Editor.Server.CodeAction(env.Ctx, &protocol.CodeActionParams{
				TextDocument: env.Editor.TextDocumentIdentifier("a.go"),
				Range:        env.RegexpSearch("a.go", c[0]).Range,
				Context:      protocol.CodeActionContext{Only: []protocol.CodeActionKind{protocol.CodeActionKind(c[1])}},
			})
			if err != nil || len(actions) != 1 {
				t.Error(c[0], err, len(actions))
				continue
			}
			action, err := env.Editor.Server.ResolveCodeAction(env.Ctx, &actions[0])
			got := fmt.Sprint(err)
			if err == nil {
				env.ApplyCodeAction(*action)
				got = env.BufferText("a.go")
				env.SetBufferContent("a.go", before)
			}
			if !strings.Contains(got, c[2]) {
				t.Errorf("%s: %s\nwant %s", c[0], got, c[2])
			}
		}
	})
}

// A method is renamed from a call of it on a generic type made concrete, and a rename that leaves
// out what only looks alike is refused.
func TestRenameMembers(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

type box[T any] struct{ v T }

func (b *box[T]) get() T { return b.v }

var n = (&box[int]{}).get()

var p *struct{ x int }

func same() {
	var q struct{ x int }
	p = &q
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		env.Rename(env.RegexpSearch("a.go", `.\.(get)`), "take")
		if got := env.BufferText("a.go"); strings.Contains(got, "get") {
			t.Error(got)
		}
		err := env.Editor.Rename(env.Ctx, env.RegexpSearch("a.go", `var p .struct. (x)`), "y")
		if err == nil || !strings.Contains(err.Error(), "would not compile") {
			t.Error(err)
		}
	})
}
