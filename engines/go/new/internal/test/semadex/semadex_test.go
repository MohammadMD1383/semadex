// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"encoding/json"
	"fmt"
	"os"
	"runtime"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
	"golang.org/x/tools/gopls/internal/util/bug"
)

func TestMain(m *testing.M) {
	bug.PanicOnBugs = true
	os.Exit(Main(m))
}

const project = `
-- go.mod --
module example.com/m

go 1.27
-- store/store.go --
package store

import (
	"errors"
	"fmt"
	"os"
)

type Getter interface {
	Get(id int) (string, error)
}

type Mem struct {
	ID     int
	names  map[int]string
	unused int
}

func (m *Mem) Get(id int) (string, error) {
	if s, ok := m.names[id]; ok {
		return s, nil
	}
	return "", errors.New("none")
}

func Dead() { fmt.Fprintln(os.Stderr, "dead") }

func helper(a, b int) int {
	return a*2 + b
}

func Use(g Getter) (string, error) {
	x := helper(1, helper(2, 3))
	return g.Get(x)
}

type Box[T any] struct{ V T }

func (b *Box[E]) Put(v E) { b.V = v }

func Steps(g Getter, path string) (*Mem, error) {
	os.Remove(path) // the old one
	s, _ := g.Get(1)
	for i := range 3 {
		fmt.Println(s, i)
	}
	if path != "" {
		fmt.Println("done")
	}
	return nil, nil
}

type Node interface{ Mark(depth int) }

type base struct{}

func (base) Mark(depth int) {}

type leaf struct{ base }

var _ Node = leaf{}

func Later(f func()) {
	defer f()
	println()
}
-- main.go --
package main

import (
	"fmt"

	"example.com/m/store"
)

func main() {
	m := &store.Mem{}
	s, err := m.Get(3)
	fmt.Println(s, err)
	fmt.Println(store.Use(m))
}
`

func options() RunOption {
	return Settings{"pullDiagnostics": true, "watchedFileDelay": "0s"}
}

// refactor does what semadex does for "fixes <at> --pick <kind> --name <name>", and returns the
// project's files after it, or the reason it was refused.
func refactor(t *testing.T, env *Env, file, at, kind, name string) (map[string]string, string) {
	t.Helper()
	env.OpenFile(file)
	actions, err := env.Editor.Server.CodeAction(env.Ctx, &protocol.CodeActionParams{
		TextDocument: env.Editor.TextDocumentIdentifier(file),
		Range:        env.RegexpSearch(file, at).Range,
		Context:      protocol.CodeActionContext{Only: []protocol.CodeActionKind{"refactor"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, a := range actions {
		if string(a.Kind) != kind {
			continue
		}
		if name != "" {
			var data map[string]any
			if err := json.Unmarshal(*a.Data, &data); err != nil {
				t.Fatal(err)
			}
			if data["newName"] == nil {
				t.Fatalf("%s takes no name", kind)
			}
			data["newName"] = name
			raw, _ := json.Marshal(data)
			msg := json.RawMessage(raw)
			a.Data = &msg
		}
		done, err := env.Editor.Server.ResolveCodeAction(env.Ctx, &a)
		if err != nil {
			return nil, err.Error()
		}
		out := make(map[string]string)
		for _, c := range done.Edit.DocumentChanges {
			if c.CreateFile != nil {
				out[env.Sandbox.Workdir.URIToPath(c.CreateFile.URI)] = ""
			}
			if c.TextDocumentEdit != nil {
				uri := c.TextDocumentEdit.TextDocument.URI
				path := env.Sandbox.Workdir.URIToPath(uri)
				before := ""
				if _, created := out[path]; !created {
					before = env.ReadWorkspaceFile(path)
				}
				after, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, []byte(before)), protocol.AsTextEdits(c.TextDocumentEdit.Edits))
				if err != nil {
					t.Fatal(err)
				}
				out[path] = string(after)
			}
		}
		return out, ""
	}
	t.Fatalf("%s is not offered at %q", kind, at)
	return nil, ""
}

func TestRefactorings(t *testing.T) {
	for _, test := range []struct {
		name, at, kind, param string
		want                  []string // in the changed files, or in the refusal
		not                   string
		refused               bool
	}{
		{"add a parameter through an interface", `func \(m \*Mem\) (Get)`, "refactor.rewrite.changeSignature", "(ctx context.Context = context.TODO(), id int) (string, error)",
			[]string{"Get(ctx context.Context, id int) (string, error)\n}", "func (m *Mem) Get(ctx context.Context, id int)", "m.Get(context.TODO(), 3)", "g.Get(context.TODO(), x)", `"context"`}, "", false},
		{"swap parameters in nested calls", `func (helper)`, "refactor.rewrite.changeSignature", "(b, a int) int",
			[]string{"func helper(b, a int) int", "helper(helper(3, 2), 1)"}, "", false},
		{"add a result", `func \(m \*Mem\) (Get)`, "refactor.rewrite.changeSignature", "(id int) (string, bool = false, error)",
			[]string{"return s, false, nil", "s, _, err := m.Get(3)"}, "", false},
		{"add a result used inside expressions", `func (helper)`, "refactor.rewrite.changeSignature", "(a, b int) (int, bool = true)",
			[]string{"result, _ := helper(2, 3)\n\tx, _ := helper(1, result)\n"}, "", false},
		{"remove a parameter that is used", `func (helper)`, "refactor.rewrite.changeSignature", "(b int) int", []string{"`a` is still used at store/store.go:"}, "", true},
		{"new parameter without a value", `func (helper)`, "refactor.rewrite.changeSignature", "(a, b, c int) int", []string{"needs a value"}, "", true},
		{"change a method that embedding passes on", `func \(base\) (Mark)`, "refactor.rewrite.changeSignature", "(depth int, on bool = true)", []string{"interface{ Mark(depth int, on bool) }"}, "", false},
		{"delete a method that embedding passes on", `func \(base\) (Mark)`, "refactor.delete.safe", "", []string{"implements an interface method"}, "", true},
		{"delete", `func (Dead)`, "refactor.delete.safe", "", nil, `"dead"`, false},
		{"delete what is used", `func (helper)`, "refactor.delete.safe", "", []string{"still used at store/store.go:"}, "", true},
		{"delete a method an interface needs", `func \(m \*Mem\) (Get)`, "refactor.delete.safe", "", []string{"implements an interface method"}, "", true},
		{"delete a field", `(unused) int`, "refactor.delete.safe", "", nil, "unused", false},
		{"extract an interface", `type (Mem)`, "refactor.extract.interface", "Store", []string{"type Store interface {\n\tGet(id int) (string, error)\n}"}, "", false},
		{"extract a generic interface", `type (Box)`, "refactor.extract.interface", "Putter", []string{"type Putter[T any] interface {\n\tPut(v T)\n}"}, "", false},
		{"constructor", `type (Mem)`, "refactor.rewrite.constructor", "NewMem(ID, names)", []string{"func NewMem(id int, names map[int]string) *Mem {\n\treturn &Mem{ID: id, names: names}\n}"}, "", false},
		{"implement an interface", `type (Box)`, "refactor.rewrite.implementInterface", "error", []string{"Error() string"}, "", false},
		{"handle an ignored error", `()os.Remove`, "refactor.rewrite.handleError", "", []string{"\tif err := os.Remove(path); err != nil {\n\t\treturn nil, err\n\t} // the old one"}, "", false},
		{"handle an error put away", `()s, _ :=`, "refactor.rewrite.handleError", "log.Print(err); return nil, err", []string{"\ts, err := g.Get(1)\n\tif err != nil {\n\t\tlog.Print(err)\n\t\treturn nil, err\n\t}", `"log"`}, "", false},
		{"surround statements", `(os.Remove.path.) //`, "refactor.rewrite.surround", "if path != os.DevNull", []string{"\tif path != os.DevNull {\n\t\tos.Remove(path) // the old one\n\t}"}, "", false},
		{"surround a defer with a function", `(defer f..)`, "refactor.rewrite.surround", "func", []string{"`defer` at line"}, "", true},
		{"surround what later code needs", `(s, _ := g.Get.1.)`, "refactor.rewrite.surround", "func", []string{"not used: s"}, "", true},
		{"unwrap", `()if path`, "refactor.rewrite.unwrap", "", []string{"\t}\n\tfmt.Println(\"done\")\n"}, `path != ""`, false},
		{"unwrap a loop whose variable is used", `()for i`, "refactor.rewrite.unwrap", "", []string{"undefined: i"}, "", true},
		{"tags", `type (Mem)`, "refactor.rewrite.addTags", "json:omitempty snakecase", []string{"`json:\"id,omitempty\"`"}, "", false},
		{"move to another package", `func (Dead)`, "refactor.move.moveDeclaration", "util/dead.go", []string{"package util", `"os"`}, "", false},
		{"extract an expression", `return (a\*2 \+ b)`, "refactor.extract.function", "calc", []string{"return calc(a, b)", "func calc(a, b int) int {\n\treturn a*2 + b\n}"}, "", false},
		{"extract a variable", `return (a\*2) \+`, "refactor.extract.variable", "double", []string{"double := a * 2\n\treturn double + b"}, "", false},
		{"extract to a name in use", `return (a\*2) \+`, "refactor.extract.variable", "a", []string{"`a` is already used"}, "", true},
	} {
		t.Run(test.name, func(t *testing.T) {
			WithOptions(options()).Run(t, project, func(t *testing.T, env *Env) {
				files, refused := refactor(t, env, "store/store.go", test.at, test.kind, test.param)
				if (refused != "") != test.refused {
					t.Fatalf("refused: %q", refused)
				}
				all := refused
				for _, text := range files {
					all += text
				}
				if test.refused && len(test.want) > 1 {
					return
				}
				for _, w := range test.want {
					if !strings.Contains(all, w) {
						t.Errorf("no %q in:\n%s", w, all)
					}
				}
				if test.not != "" && strings.Contains(all, test.not) {
					t.Errorf("%q still in:\n%s", test.not, all)
				}
			})
		})
	}
}

func TestChangeSignatureArgumentOrder(t *testing.T) {
	const src = `
-- go.mod --
module example.com/m

go 1.24
-- main.go --
package main

type Box struct{ N int }

var global int

func side(n int) int       { global += n; return global }
func inc(p *int) int       { *p++; return *p }
func f(a, b int) int       { return a + b }
func g(a int) int          { return a }
func use(b *Box) int {
	plain := 1
	addr := 2
	_ = plain + addr
	return 0
}
`
	for _, tc := range []struct {
		name, body, target, param string
		refused                   bool
		want                      string
	}{
		{"two calls swapped", "return f(side(1), side(2))", `func (f)`, "(b, a int) int", true, "another order"},
		{"field and call swapped", "return f(b.N, side(1))", `func (f)`, "(b, a int) int", true, "another order"},
		{"global and call swapped", "return f(global, side(1))", `func (f)`, "(b, a int) int", true, "another order"},
		{"addressed local and call swapped", "return f(addr, inc(&addr))", `func (f)`, "(b, a int) int", true, "another order"},
		{"literal and call swapped", "return f(1, side(2))", `func (f)`, "(b, a int) int", false, "f(side(2), 1)"},
		{"plain local and call swapped", "return f(plain, side(2))", `func (f)`, "(b, a int) int", false, "f(side(2), plain)"},
		{"two field reads swapped", "return f(b.N, global)", `func (f)`, "(b, a int) int", false, "f(global, b.N)"},
		{"call added before call", "return g(side(1))", `func (g)`, "(c int = side(2), a int) int", true, "would call `side(2)` before `side(1)`"},
		{"call added before field", "return g(b.N)", `func (g)`, "(c int = side(2), a int) int", true, "would call `side(2)` before `b.N`"},
		{"literal added before call", "return g(side(1))", `func (g)`, "(c int = 0, a int) int", false, "g(0, side(1))"},
		{"call added before plain local", "return g(plain)", `func (g)`, "(c int = side(2), a int) int", false, "g(side(2), plain)"},
		{"call added after call", "return g(side(1))", `func (g)`, "(a int, c int = side(2)) int", false, "g(side(1), side(2))"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			code := strings.Replace(src, "return 0", tc.body, 1)
			WithOptions(options()).Run(t, code, func(t *testing.T, env *Env) {
				files, refused := refactor(t, env, "main.go", tc.target, "refactor.rewrite.changeSignature", tc.param)
				if (refused != "") != tc.refused {
					t.Fatalf("refused = %q, want refused=%v", refused, tc.refused)
				}
				got := refused
				if !tc.refused {
					got = files["main.go"]
				}
				if !strings.Contains(got, tc.want) {
					t.Errorf("want %q in:\n%s", tc.want, got)
				}
			})
		})
	}
}

// check returns the errors of the whole project by file.
func check(t *testing.T, env *Env) map[string][]string {
	t.Helper()
	report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
	if err != nil {
		t.Fatal(err)
	}
	out := make(map[string][]string)
	for _, item := range report.Items {
		r := item.Value.(protocol.WorkspaceFullDocumentDiagnosticReport)
		path := env.Sandbox.Workdir.URIToPath(r.URI)
		if r.Kind == string(protocol.DiagnosticUnchanged) {
			out[path] = nil
			continue
		}
		out[path] = []string{}
		for _, d := range r.Items {
			if d.Severity == protocol.SeverityError {
				out[path] = append(out[path], d.MessageString())
			}
		}
	}
	return out
}

func TestCheckWholeProject(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.27
-- a/a.go --
package a

func A() int { return "x" }
-- a/clean.go --
package a
-- b/b.go --
package b

func B() {
-- b/other.go --
package b

var _ = Lost()
-- c/tagged.go --
//go:build special

package c

var _ = Elsewhere
-- c/c.go --
package c
-- c/testdata/bad.go --
package bad

var _ = Elsewhere
-- _samples/one.go --
package main

func main() {}
-- _samples/two.go --
package main

func main() { nowhere() }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		got := check(t, env)
		if len(got["a/a.go"]) != 1 {
			t.Errorf("a.go: %q", got["a/a.go"])
		}
		if clean, listed := got["a/clean.go"]; !listed || len(clean) > 0 {
			t.Errorf("clean.go: listed %v, %q", listed, clean)
		}
		// b.go doesn't parse, so what seems missing in other.go may be there.
		if len(got["b/b.go"]) == 0 || len(got["b/other.go"]) > 0 {
			t.Errorf("b: %q, %q", got["b/b.go"], got["b/other.go"])
		}
		// Go ignores these; whoever names one gets an answer.
		for _, f := range []string{"c/testdata/bad.go", "_samples/two.go"} {
			if ds, listed := got[f]; !listed || ds != nil {
				t.Errorf("%s: listed %v, %q", f, listed, ds)
			}
		}
		env.OpenFile("_samples/two.go")
		if ds := env.Diagnostics("_samples/two.go"); len(ds) != 1 || ds[0].MessageString() != "undefined: nowhere" {
			t.Errorf("two.go: %v", ds)
		}
		env.OpenFile("c/tagged.go")
		r, err := env.Editor.Server.Diagnostic(env.Ctx, &protocol.DocumentDiagnosticParams{TextDocument: env.Editor.TextDocumentIdentifier("c/tagged.go")})
		if err != nil {
			t.Fatal(err)
		}
		ds := r.Value.(protocol.RelatedFullDocumentDiagnosticReport).Items
		if len(ds) != 1 || !strings.Contains(ds[0].MessageString(), "Elsewhere") || !slices.Equal(got["c/tagged.go"], []string{ds[0].MessageString()}) {
			t.Errorf("tagged.go: %v, and %q", ds, got["c/tagged.go"])
		}
	})
}

// A test file that gains an import has its package loaded again. References must wait for that.
func TestReferencesAfterImport(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.27
-- a.go --
package m

func F() {}
-- a_test.go --
package m

import "testing"

func TestF(t *testing.T) { F() }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		env.OpenFile("a_test.go")
		check(t, env)
		env.RegexpReplace("a_test.go", `import "testing"`, "import (\n\t\"testing\"\n\t\"unsafe\"\n)\nvar _ unsafe.Pointer")
		if refs := env.References(env.RegexpSearch("a.go", "F")); len(refs) != 2 {
			t.Errorf("got %v", refs)
		}
	})
}

const systems = `
-- go.mod --
module example.com/m

go 1.26
-- disk/disk.go --
package disk

func Free(path string) int { return free(path) + limit() }

func limit() int { return 1 }

func Unused() {}

var _ int = system

type Labeled interface{ Label() string }
-- disk/linux.go --
//go:build !windows

package disk

const system = 1
-- disk/free_other.go --
//go:build !windows

package disk

func free(path string) int { return len(path) }
-- disk/free_windows.go --
package disk

func free(path string) int { return len(path) + limit() }

const system = "windows"

type drive struct{}

func (drive) Label() string { return "C" }

var _ Labeled = drive{}
-- slow.go --
//go:build slow && !fast

package m

import "example.com/m/disk"

func Slow() int { disk.Unused(); return disk.Free("/") }

var wrong int = ""
-- never.go --
//go:build ignore

package main

func main() { Unused() }
`

func TestOtherBuilds(t *testing.T) {
	otherOS := "windows"
	if runtime.GOOS == "windows" {
		otherOS = "linux"
	}
	otherFile := fmt.Sprintf("disk/free_%s.go", otherOS)
	otherTag := "GOOS=" + otherOS
	fixture := strings.ReplaceAll(systems, "windows", otherOS)
	WithOptions(options()).Run(t, fixture, func(t *testing.T, env *Env) {
		all := check(t, env)
		if got := all["disk/disk.go"]; len(got) != 1 || !strings.Contains(got[0], otherTag) {
			t.Errorf("disk.go: %q", got)
		}
		if got := all["slow.go"]; len(got) != 1 {
			t.Errorf("slow.go: %q", got)
		}
		// Remembered, but not after a change.
		env.OpenFile("disk/disk.go")
		env.RegexpReplace("disk/disk.go", "var _ int = system", "")
		if got := check(t, env); len(got["disk/disk.go"]) != 0 || len(got["slow.go"]) != 1 {
			t.Errorf("after an edit: %q", got)
		}
		env.RegexpReplace("disk/disk.go", "func Unused", "var _ int = system\n\nfunc Unused")
		if got := check(t, env); len(got["disk/disk.go"]) != 1 {
			t.Errorf("after another edit: %q", got)
		}
		env.SaveBuffer("disk/disk.go")
		env.CloseBuffer("disk/disk.go")
		// Checked without anybody naming the tag.
		env.OpenFile("slow.go")
		if ds := env.Diagnostics("slow.go"); len(ds) != 1 || !strings.Contains(ds[0].MessageString(), "cannot use") {
			t.Errorf("slow.go: %v", ds)
		}
		env.CloseBuffer("slow.go")

		env.OpenFile("disk/disk.go")
		files := func(locs []protocol.Location) string {
			var out []string
			for _, l := range locs {
				out = append(out, fmt.Sprintf("%s:%d", env.Sandbox.Workdir.URIToPath(l.URI), l.Range.Start.Line+1))
			}
			slices.Sort(out)
			return strings.Join(out, " ")
		}
		if got, want := files(env.References(env.RegexpSearch("disk/disk.go", "func (Free)"))), "disk/disk.go:3 slow.go:7"; got != want {
			t.Errorf("got %s, want %s", got, want)
		}
		if got, want := files(env.References(env.RegexpSearch("disk/disk.go", "func (limit)"))), "disk/disk.go:3 disk/disk.go:5 "+otherFile+":3"; got != want {
			t.Errorf("got %s, want %s", got, want)
		}
		if _, refused := refactor(t, env, "disk/disk.go", "func (Unused)", "refactor.delete.safe", ""); !strings.Contains(refused, "-tags=slow") {
			t.Errorf("Unused is used: %q", refused)
		}

		// The other OS build has an error of its own, which must not keep its files from being renamed.
		env.Rename(env.RegexpSearch("disk/disk.go", "(Label)\\("), "Name")
		env.OpenFile(otherFile)
		if text := env.BufferText(otherFile); !strings.Contains(text, "(drive) Name()") {
			t.Errorf("%s:\n%s", otherFile, text)
		}
		env.CloseBuffer(otherFile)

		// From one system's file through the call to the other's.
		env.OpenFile("disk/free_other.go")
		env.Rename(env.RegexpSearch("disk/free_other.go", "func (free)"), "room")
		for _, f := range []string{"disk/disk.go", "disk/free_other.go", otherFile} {
			env.OpenFile(f)
			if text := env.BufferText(f); strings.Contains(text, "free(") || !strings.Contains(text, "room(") {
				t.Errorf("%s:\n%s", f, text)
			}
		}
	})
}

func TestFixOfWarning(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import (
	"io"
	"os"
)

func Read(name string) ([]byte, error) {
	f, err := os.Open(name)
	if err != nil {
		return nil, err
	}
	return io.ReadAll(f)
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("a.go")
		ds := env.Diagnostics("a.go")
		if len(ds) != 1 || ds[0].MessageString() != "f is never closed" {
			t.Fatalf("got %v", ds)
		}
		for _, a := range env.CodeActionForFile("a.go", ds) {
			if a.Title == "Add defer f.Close()" {
				env.ApplyCodeAction(a)
				if ds := env.Diagnostics("a.go"); len(ds) != 0 {
					t.Errorf("got %v", ds)
				}
				return
			}
		}
		t.Error("no fix")
	})
}
