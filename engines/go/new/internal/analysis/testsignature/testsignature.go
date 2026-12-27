// Part of semadex, not of gopls. See engines/go/README.md.

// Package testsignature finds tests that `go test` refuses for their parameters or results. They
// compile, so nothing else says it, and then no test of the package runs.
package testsignature

import (
	"go/ast"
	"strings"
	"unicode"
	"unicode/utf8"

	"golang.org/x/tools/go/analysis"
)

var Analyzer = &analysis.Analyzer{
	Name: "testsignature",
	Doc: `report tests with a signature that go test refuses

A test has to be func TestXxx(t *testing.T), a benchmark takes *testing.B, a fuzz test *testing.F and
TestMain *testing.M. With another one, go test runs no test of the package.`,
	Run:              run,
	RunDespiteErrors: true, // it goes by the syntax
}

func run(pass *analysis.Pass) (any, error) {
	for _, f := range pass.Files {
		if !strings.HasSuffix(pass.Fset.Position(f.FileStart).Filename, "_test.go") {
			continue
		}
		for _, d := range f.Decls {
			if fn, ok := d.(*ast.FuncDecl); ok && fn.Recv == nil {
				check(pass, fn)
			}
		}
	}
	return nil, nil
}

func check(pass *analysis.Pass, fn *ast.FuncDecl) {
	name := fn.Name.Name
	want := ""
	switch {
	case name == "TestMain":
		if takes(fn, "T") {
			return // a test of that name
		}
		want = "M"
	case isTest(name, "Test"):
		want = "T"
	case isTest(name, "Benchmark"):
		want = "B"
	case isTest(name, "Fuzz"):
		want = "F"
	default:
		return
	}
	if fn.Type.TypeParams.NumFields() > 0 {
		pass.ReportRangef(fn.Name, "go test refuses %s: test functions cannot have type parameters", name)
		return
	}
	if takes(fn, want) {
		return
	}
	signature := "(" + strings.ToLower(want) + " *testing." + want + ")"
	end := fn.Type.Params.End()
	if fn.Type.Results != nil {
		end = fn.Type.Results.End()
	}
	pass.Report(analysis.Diagnostic{
		Pos: fn.Name.Pos(), End: fn.Name.End(),
		Message: "go test refuses the signature of " + name + "; it must be func " + name + signature,
		SuggestedFixes: []analysis.SuggestedFix{{
			Message:   "Change the signature to " + signature,
			TextEdits: []analysis.TextEdit{{Pos: fn.Type.Params.Pos(), End: end, NewText: []byte(signature)}},
		}},
	})
}

// takes reports whether a function is a test that takes *testing.T, or another type of that name: go
// test goes by the syntax too.
func takes(fn *ast.FuncDecl, name string) bool {
	params := fn.Type.Params.List
	if fn.Type.Results.NumFields() > 0 || len(params) != 1 || len(params[0].Names) > 1 {
		return false
	}
	ptr, ok := params[0].Type.(*ast.StarExpr)
	if !ok {
		return false
	}
	switch t := ptr.X.(type) {
	case *ast.Ident:
		return t.Name == name
	case *ast.SelectorExpr:
		return t.Sel.Name == name
	}
	return false
}

func isTest(name, prefix string) bool {
	rest, ok := strings.CutPrefix(name, prefix)
	first, _ := utf8.DecodeRuneInString(rest)
	return ok && (rest == "" || !unicode.IsLower(first))
}
