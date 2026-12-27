// Part of semadex, not of gopls. See engines/go/README.md.

package semadex

import (
	"fmt"
	"slices"
	"strings"
	"testing"

	"golang.org/x/tools/gopls/internal/protocol"
	. "golang.org/x/tools/gopls/internal/test/integration"
)

const pages = `
-- go.mod --
module example.com/shop

go 1.26
-- store/store.go --
package store

type User struct {
	Name string
	Tags []Tag
}

type Tag struct{ Label string }

func (u *User) Greeting(loud bool) string { return u.Name }
-- web/web.go --
package web

import (
	"embed"
	"html/template"
	"io"
	"strings"
	text "text/template"

	"example.com/shop/store"
)

//go:embed pages/*.html
var pages embed.FS

var all = template.Must(template.New("").Funcs(template.FuncMap{"upper": strings.ToUpper}).ParseFS(pages, "pages/*.html"))

type page struct {
	Title string
	User  *store.User
}

type other struct{ Title string }

func render(w io.Writer, name string, data any) error {
	return all.ExecuteTemplate(w, name, data)
}

func Home(w io.Writer, u *store.User) error { return render(w, "home.html", page{"Home", u}) }

func About(w io.Writer) error { return render(w, "about.html", other{"About"}) }

func Missing(w io.Writer) error { return render(w, "nothing.html", nil) }

var mail = text.Must(text.New("mail").Parse("Dear {{.Name}},\n" + ` + "`{{range .Tags}}{{.Label}} {{.Nope}}{{end}}`" + `))

func Mail(w io.Writer, u store.User) error { return mail.Execute(w, u) }
-- tag/tag.go --
package tag

import (
	"io"
	"text/template"
)

type Info struct{}

func (*Info) ID() string { return "" }

func parse(name, text string) (*template.Template, error) { return template.New(name).Parse(text) }

// Each of these has a text of its own, by way of the same function.
func Write(w io.Writer, i Info, text string) {
	t, _ := parse("a", text)
	t.Execute(w, &i)
}

func Use(w io.Writer) {
	Write(w, Info{}, "{{.ID}}")
	t, _ := parse("b", "{{.}}{{.ID}}")
	t.Execute(w, "text")
}
-- web/pages/home.html --
{{define "head"}}<title>{{.Title | upper}}</title>{{end}}
{{template "head" .}} {{$u := .User}}{{$u.Name}} {{with .User}}{{.Greeting}}{{end}}
{{range $i, $t := .User.Tags}}{{$t.Label}} {{$.Title}} {{$t.label}}{{end}}
{{(index .User.Tags 0).Label}} {{lower .Title}} {{.User.Phone}}
-- web/pages/about.html --
{{template "head" .}}{{template "foot"}}
`

func TestTemplates(t *testing.T) {
	options := Settings{"pullDiagnostics": true, "watchedFileDelay": "0s", "templateExtensions": []string{"html"}}
	WithOptions(options).Run(t, pages, func(t *testing.T, env *Env) {
		env.OpenFile("web/web.go")
		report, err := env.Editor.Server.DiagnosticWorkspace(env.Ctx, &protocol.WorkspaceDiagnosticParams{})
		if err != nil {
			t.Fatal(err)
		}
		var got []string
		for _, item := range report.Items {
			if full, ok := item.Value.(protocol.WorkspaceFullDocumentDiagnosticReport); ok {
				for _, d := range full.Items {
					got = append(got, fmt.Sprintf("%s:%d:%d %s", env.Sandbox.Workdir.URIToPath(full.URI), d.Range.Start.Line+1, d.Range.Start.Character+1, d.MessageString()))
				}
			}
		}
		slices.Sort(got)
		want := []string{
			"tag/tag.go:22:30 string has no field or method ID",
			"web/pages/about.html:1:34 no template is named \"foot\"",
			"web/pages/home.html:2:67 Greeting takes 1 argument, not 0",
			"web/pages/home.html:3:61 store.Tag has nothing exported named label, and templates see nothing else",
			"web/pages/home.html:4:34 function \"lower\" is not defined",
			"web/pages/home.html:4:57 *store.User has no field or method Phone",
			"web/web.go:33:53 no template is named \"nothing.html\"",
			"web/web.go:35:97 store.Tag has no field or method Nope",
		}
		if !slices.Equal(got, want) {
			t.Errorf("got\n%s\nwant\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
		}

		env.OpenFile("web/pages/home.html")
		env.OpenFile("web/pages/about.html")
		env.OpenFile("store/store.go")
		loc := env.RegexpSearch("web/pages/home.html", `\$t\.()Label`)
		if at := env.FirstDefinition(loc); at != env.RegexpSearch("store/store.go", "Label") {
			t.Errorf("definition of Label: %v", at)
		}
		if refs := env.References(env.RegexpSearch("store/store.go", "()Label")); len(refs) != 4 {
			t.Errorf("references to Label: %v", refs)
		}
		if refs := env.References(env.RegexpSearch("web/pages/about.html", "head")); len(refs) != 3 {
			t.Errorf("references to the template head: %v", refs)
		}

		// Both types that the template is used with keep the same name for its title.
		env.Rename(env.RegexpSearch("web/web.go", "()Title string\n\tUser"), "Heading")
		env.Rename(env.RegexpSearch("web/pages/home.html", "()head\" ."), "top")
		env.Rename(env.RegexpSearch("web/pages/home.html", `Greeting`), "Hello")
		env.SaveBuffer("web/web.go")
		home, web := env.BufferText("web/pages/home.html"), env.BufferText("web/web.go")
		for _, s := range []string{`{{define "top"}}<title>{{.Heading | upper}}`, `{{template "top" .}}`, "{{$.Heading}}", "{{lower .Heading}}", "{{.Hello}}"} {
			if !strings.Contains(home, s) {
				t.Errorf("%q is not in\n%s", s, home)
			}
		}
		if n := strings.Count(web, "Heading string"); n != 2 {
			t.Errorf("%d of 2 fields renamed:\n%s", n, web)
		}
		if _, err := env.Editor.Server.Rename(env.Ctx, &protocol.RenameParams{
			TextDocument: protocol.TextDocumentIdentifier{URI: env.Sandbox.Workdir.URI("web/web.go")},
			Position:     env.RegexpSearch("web/web.go", "()Heading string").Range.Start, NewName: "heading",
		}); err == nil || !strings.Contains(err.Error(), "only see exported names") {
			t.Errorf("a template can't use an unexported field: %v", err)
		}
	})
}

// A method with a pointer receiver that is called on a value gets its address.
func TestTemplateReceiver(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- main.go --
package main

import (
	"os"
	"text/template"
)

type T struct{}

func (t *T) Ok() bool { return true }

var tmpl = template.Must(template.New("").Parse("{{.Ok}} {{.No}}"))

func (t *T) write() { tmpl.Execute(os.Stdout, t) }

func (t T) copy() { tmpl.Execute(os.Stdout, t) }

func main() {
	v := T{}
	v.write()
	(&v).write()
}
`
	WithOptions(options()).Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), `main.go:12 *main.T has no field or method No
main.go:12 main.T has no field or method No
main.go:12 method Ok needs a pointer, and the template gets a main.T`)
	})
}

// A template looks for fields and methods apart, so one of each at the same depth is no problem.
func TestTemplateFieldBesideMethod(t *testing.T) {
	const files = `
-- go.mod --
module example.com/m

go 1.26
-- a.go --
package m

import (
	"io"
	"text/template"
)

type Index struct{ Models, Both []string }

type Other struct{ Both int }

type Renderer struct{}

func (*Renderer) Models(int) error { return nil }

var t = template.Must(template.New("").Parse("{{range .Models}}{{.}}{{end}} {{.Both}}"))

func render(w io.Writer, i *Index, r *Renderer) error {
	return t.Execute(w, &struct {
		*Index
		*Renderer
		Other
	}{i, r, Other{}})
}
`
	Run(t, files, func(t *testing.T, env *Env) {
		compare(t, checkAll(t, env), "a.go:16 *struct{*m.Index; *m.Renderer; m.Other} has no field or method Both")
	})
}
