// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

const withC = `
-- go.mod --
module example.com/m

go 1.26
-- num.h --
// A point.
typedef struct { int x; int y; } point;
#define LIMIT 10
int add(int a, int b);
int sub(int a, int b);
-- num.c --
#include "num.h"
int add(int a, int b) { return a + b; }
int sub(int a, int b) { return a - b; }
-- num.go --
package m

/*
#include "num.h"
static int twice(int n) { return add(n, n); }
*/
import "C"

func Sum(a, b int) int { return int(C.add(C.int(a), C.int(b))) }

func Twice(n int) int { return int(C.twice(C.int(n))) }

type Point struct{ p C.point }

func (p *Point) X() int { return int(p.p.x) + C.LIMIT }
`

func TestC(t *testing.T) {
	if _, err := exec.LookPath("gcc"); err != nil {
		t.Skip("no C compiler")
	}
	WithOptions(options()).Run(t, withC, func(t *testing.T, env *Env) {
		env.OpenFile("num.go")
		check := func(want ...string) {
			t.Helper()
			report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
			if err != nil {
				t.Fatal(err)
			}
			var got []string
			for _, item := range report.Items {
				if full, ok := item.Value.(protocol.WorkspaceFullDocumentDiagnosticReport); ok {
					for _, d := range full.Items {
						got = append(got, fmt.Sprintf("%s:%d %s", env.Sandbox.Workdir.URIToPath(full.URI), d.Range.Start.Line+1, d.MessageString()))
					}
				}
			}
			if !slices.Equal(got, want) {
				t.Errorf("got %q, want %q", got, want)
			}
		}
		check()

		for what, want := range map[string]string{
			`C\.()add`: "num.c:2 num.h:4", `C\.()twice`: "num.go:5", `C\.()point`: "num.h:2", `p\.p\.()x`: "num.h:2", `C\.()LIMIT`: "num.h:3",
		} {
			loc := env.RegexpSearch("num.go", what)
			locs, err := env.Editor.Server.Definition(env.Ctx, &protocol.DefinitionParams{TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(loc)})
			var got []string
			for _, l := range locs {
				got = append(got, fmt.Sprintf("%s:%d", env.Sandbox.Workdir.URIToPath(l.URI), l.Range.Start.Line+1))
			}
			if strings.Join(got, " ") != want {
				t.Errorf("definition of %s: %v %v, want %s", what, got, err, want)
			}
		}
		if h, _ := env.Hover(env.RegexpSearch("num.go", `C\.()point`)); h == nil || !strings.Contains(h.Value, "} point;\n```\n\nA point.") {
			t.Errorf("documentation of point: %v", h)
		}
		if refs := env.References(env.RegexpSearch("num.go", `C\.()add`)); len(refs) != 4 {
			t.Errorf("references to add: %v", refs)
		}
		if refs := env.References(env.RegexpSearch("num.go", `p\.p\.()x`)); len(refs) != 2 {
			t.Errorf("references to x: %v", refs)
		}

		// The types that cgo writes follow the C code and the names in use.
		env.RegexpReplace("num.go", `C\.add`, "C.sub")
		check()
		env.RegexpReplace("num.go", `add\(n, n\);`, "add(n, n)")
		if runtime.GOOS == "darwin" {
			check("num.go:5 expected ';' after return statement") // clang
		} else {
			check("num.go:5 expected ';' before '}' token")
		}
		env.RegexpReplace("num.go", `add\(n, n\)`, "add(n, n);")
		check()
		// Sent from here, because the editor of these tests does it in its own time.
		header := env.Sandbox.Workdir.URI("num.h")
		if err := os.WriteFile(header.Path(), []byte("typedef struct { int x; } point;\n#define LIMIT 10\nint add(int a, int b);\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		env.Editor.Server.DidChangeWatchedFiles(env.Ctx, &protocol.DidChangeWatchedFilesParams{Changes: []protocol.FileEvent{{URI: header, Type: protocol.Changed}}})
		check("num.go:9 could not determine what C.sub refers to")
	})
}

func TestRenameC(t *testing.T) {
	if _, err := exec.LookPath("gcc"); err != nil {
		t.Skip("no C compiler")
	}
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- num.h --
// A point.
typedef struct point { int x; int y; } point;
#define LIMIT 10
#define TWICE(n) add(n, n)
#define CALL(what) call_##what()
int add(int a, int b);
int norm(point *p);
int outside(void);
static int call_me(void) { return 1; }
static int pasted(void) { return CALL(me); }
-- num.c --
#include <stddef.h>
#include "num.h"
// add adds.
int add(int a, int b) { return a + b; }
int norm(point *p) { int x = p->x; struct point q = { .x = 1 }; return x * TWICE(q.x) + offsetof(point, x); }
-- num.go --
package m

/*
#include "num.h"
static int twice(int n) { return add(n, n); }
*/
import "C"
import "unsafe"

func Sum(a, b int) int { return int(C.add(C.int(a), C.int(b))) }

func All(n int) int { return int(C.twice(C.int(n)) + C.norm(&C.point{x: 1}) + C.sizeof_point + C.pasted() + C.call_me() + C.outside()) }

type Point struct{ p C.struct_point }

func (p *Point) X() int { return int(p.p.x) + C.LIMIT + int(unsafe.Sizeof(p)) }
-- num_plan9.go --
package m

/*
int add(int a, int b);
*/
import "C"

func other() { C.add(1, 2) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		env.OpenFile("num.go")
		for _, test := range []struct{ at, to, file, want string }{
			{`C\.()add`, "plus", "num.h", "#define TWICE(n) plus(n, n)\n#define CALL(what) call_##what()\nint plus(int a, int b);"},
			{`C\.()add`, "plus", "num.c", "// add adds.\nint plus(int a, int b) {"},
			{`C\.()add`, "plus", "num.go", "return plus(n, n); }"},
			{`C\.()add`, "plus", "num.go", "int(C.plus("},
			{`C\.()add`, "plus", "num_plan9.go", "C.plus(1, 2)"},
			{`C\.()add`, "norm", "", "already a name in C"},
			{`C\.()add`, "abs-1", "", "not a name in C"},
			{`C\.()add`, "range", "", "a word of Go"},
			{`C\.()point`, "spot", "num.h", "typedef struct spot { int x; int y; } spot;"},
			{`C\.()point`, "spot", "num.go", "C.norm(&C.spot{x: 1}) + C.sizeof_spot"},
			{`C\.()struct_point`, "spot", "num.go", "p C.struct_spot }"},
			{`C\.()LIMIT`, "MOST", "num.h", "#define MOST 10"},
			{`p\.p\.()x`, "left", "num.h", "{ int left; int y; }"},
			{`p\.p\.()x`, "left", "num.c", "int x = p->left; struct point q = { .left = 1 }; return x * TWICE(q.left) + offsetof(point, left);"},
			{`p\.p\.()x`, "left", "num.go", "C.point{left: 1}"},
			{`p\.p\.()x`, "type", "num.go", "int(p.p._type)"},
			{`C\.()call_me`, "call_you", "", "a macro makes the name"},
			{`C\.()outside`, "inside", "", "is only declared"},
		} {
			loc := env.RegexpSearch("num.go", test.at)
			edit, err := env.Editor.Server.Rename(env.Ctx, &protocol.RenameParams{TextDocumentPositionParams: protocol.LocationTextDocumentPositionParams(loc), NewName: test.to})
			if err != nil {
				if test.file != "" || !strings.Contains(err.Error(), test.want) {
					t.Errorf("%s to %s: %v", test.at, test.to, err)
				}
				continue
			}
			got := ""
			for _, ch := range edit.DocumentChanges {
				uri := ch.TextDocumentEdit.TextDocument.URI
				if env.Sandbox.Workdir.URIToPath(uri) != test.file {
					continue
				}
				b, err := os.ReadFile(uri.Path())
				if err != nil {
					t.Fatal(err)
				}
				out, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, b), protocol.AsTextEdits(ch.TextDocumentEdit.Edits))
				if err != nil {
					t.Fatal(err)
				}
				got = string(out)
			}
			if test.file == "" || !strings.Contains(got, test.want) {
				t.Errorf("%s to %s: got\n%s\nwant %s", test.at, test.to, got, test.want)
			}
		}
	})
}

// The go command would compile a source like this one each time, so the engine asks the C compiler
// itself.
func TestLargeC(t *testing.T) {
	if _, err := exec.LookPath("gcc"); err != nil {
		t.Skip("no C compiler")
	}
	long := strings.Repeat("// A line that makes this source as large as those of some libraries are.\n", 8000)
	files := `
-- go.mod --
module example.com/m

go 1.26
-- wide.h --
typedef struct { int x; } point;
int width(point p);
-- wide.c --
#include "wide.h"
#ifdef WIDE
int width(point p) { return p.x + WIDE; }
#endif
` + long + `
-- wide.go --
package m

// #cgo CFLAGS: -DWIDE=2
// #include "wide.h"
import "C"

func Width() int { return int(C.width(C.point{x: 1})) }
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		check := func(want string) {
			t.Helper()
			report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
			if err != nil {
				t.Fatal(err)
			}
			var got []string
			seen := false
			for _, item := range report.Items {
				if full, ok := item.Value.(protocol.WorkspaceFullDocumentDiagnosticReport); ok {
					name := env.Sandbox.Workdir.URIToPath(full.URI)
					seen = seen || name == "wide.c"
					for _, d := range full.Items {
						got = append(got, fmt.Sprintf("%s:%d", name, d.Range.Start.Line+1))
					}
				}
			}
			if !seen || strings.Join(got, " ") != want {
				t.Errorf("got %q, want %q; wide.c checked: %v", got, want, seen)
			}
		}
		write := func(name, old, new string) {
			t.Helper()
			uri := env.Sandbox.Workdir.URI(name)
			text, err := os.ReadFile(uri.Path())
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(uri.Path(), []byte(strings.Replace(string(text), old, new, 1)), 0o644); err != nil {
				t.Fatal(err)
			}
			env.Editor.Server.DidChangeWatchedFiles(env.Ctx, &protocol.DidChangeWatchedFilesParams{Changes: []protocol.FileEvent{{URI: uri, Type: protocol.Changed}}})
		}
		check("")
		write("wide.c", "p.x + WIDE", "p.y + WIDE")
		check("wide.c:3")
		check("wide.c:3") // remembered
		write("wide.h", "int x;", "int x, y;")
		check("")
	})
}

// Build tags often ask for a C library that only some have installed. The files that belong to every
// build are not wrong because of that.
func TestTagNeedsLibrary(t *testing.T) {
	if _, err := exec.LookPath("gcc"); err != nil {
		t.Skip("no C compiler")
	}
	const files = withC + `
-- installed.go --
//go:build installed

package m

// #include <there_is_no_such_library.h>
import "C"

var _ = undefinedHere
-- lone.c --
int lone = nothing;
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
		if err != nil {
			t.Fatal(err)
		}
		var got []string
		for _, item := range report.Items {
			if full, ok := item.Value.(protocol.WorkspaceFullDocumentDiagnosticReport); ok {
				for _, d := range full.Items {
					if d.Severity == protocol.SeverityError {
						got = append(got, fmt.Sprintf("%s:%d %s", env.Sandbox.Workdir.URIToPath(full.URI), d.Range.Start.Line+1, d.MessageString()))
					}
				}
			}
		}
		if len(got) != 2 || !strings.HasPrefix(got[0], "installed.go:8 undefined: undefinedHere") || !strings.HasPrefix(got[1], "lone.c:1 ") {
			t.Errorf("got %q", got)
		}
	})
}
