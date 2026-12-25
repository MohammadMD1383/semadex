// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"encoding/json"
	"os"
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
			[]string{"return s, false, nil", "s, _, err := m.Get(3)"}, "", true}, // Use returns the results directly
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
		env.OpenFile("c/tagged.go")
		r, err := env.Editor.Server.Diagnostic(env.Ctx, &protocol.DocumentDiagnosticParams{TextDocument: env.Editor.TextDocumentIdentifier("c/tagged.go")})
		if err != nil {
			t.Fatal(err)
		}
		ds := r.Value.(protocol.RelatedFullDocumentDiagnosticReport).Items
		if len(ds) != 1 || ds[0].Severity != protocol.SeverityInformation || !strings.Contains(ds[0].MessageString(), "special") {
			t.Errorf("tagged.go: %v", ds)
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
