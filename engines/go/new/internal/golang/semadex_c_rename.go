// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"go/types"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/internal/diff"
	"golang.org/x/tools/internal/moremaps"
)

// A cWordAt is a word in C code, macros included.
type cWordAt struct {
	text   string
	at     int
	member bool // behind . or ->
}

// cWords returns the words of C code that are not in comments or strings.
func cWords(text string) (out []cWordAt) {
	prev := "" // the last token
	fresh := true
	for i := 0; i < len(text); {
		rest := text[i:]
		c := rest[0]
		switch {
		case c == '\\' && len(rest) > 1 && rest[1] == '\n':
			i += 2
		case c == '\n':
			fresh = true
			i++
		case c == ' ' || c == '\t' || c == '\r' || c == '\f' || c == '\v':
			i++
		case strings.HasPrefix(rest, "//"):
			if i = strings.IndexByte(rest, '\n') + i; !strings.Contains(rest, "\n") {
				return out
			}
		case strings.HasPrefix(rest, "/*"):
			n := strings.Index(rest[2:], "*/")
			if n < 0 {
				return out
			}
			i += n + 4
		case c == '#' && fresh:
			fresh, prev = false, "#"
			if m := cInclude.FindString(rest); m != "" {
				i += len(m)
			} else {
				i++
			}
		case c == '"' || c == '\'':
			end := i + 1
			for end < len(text) && text[end] != c && text[end] != '\n' {
				if text[end] == '\\' {
					end++
				}
				end++
			}
			i, prev, fresh = min(end+1, len(text)), "", false
		case isCWord(c):
			end := i
			for end < len(text) && isCWord(text[end]) {
				end++
			}
			w := text[i:end]
			if c < '0' || c > '9' {
				out = append(out, cWordAt{text: w, at: i, member: prev == "." || prev == "->"})
			}
			i, prev, fresh = end, w, false
		default:
			if strings.HasPrefix(rest, "->") {
				prev = "->"
				i += 2
			} else {
				prev = rest[:1]
				i++
			}
			fresh = false
		}
	}
	return out
}

var cInclude = regexp.MustCompile(`^#[ \t]*(include|import|error|warning|pragma|cgo)\b[^\n]*`)

func isCWord(c byte) bool {
	return c == '_' || c >= '0' && c <= '9' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= 0x80
}

// cPrefixes are what cgo puts before a C name to say more about it.
var cPrefixes = []string{"struct_", "union_", "enum_", "sizeof_struct_", "sizeof_union_", "sizeof_enum_", "sizeof_"}

// inGo returns how Go code can write a C name after `C.`.
func inGo(name string) map[string]string {
	out := map[string]string{name: ""}
	for _, p := range cPrefixes {
		out[p+name] = p
	}
	return out
}

func (c *SemadexC) plain() string {
	name := c.Name
	for _, k := range []string{"struct_", "union_", "enum_"} {
		name = strings.TrimPrefix(name, k)
	}
	return name
}

// A cSource is C code of the project: a file, or the comment above import "C" in a Go file.
type cSource struct {
	uri  protocol.DocumentURI
	text string // of the file, with blanks where a Go file has no C code
}

// cSources returns the C code in folders. From Go files, those left out of the build too, it returns
// what else they have under names.
func cSources(ctx context.Context, snapshot *cache.Snapshot, dirs []string) (out []cSource, goFiles map[protocol.DocumentURI]*ast.File, fset *token.FileSet) {
	goFiles, fset = make(map[protocol.DocumentURI]*ast.File), token.NewFileSet()
	for _, dir := range dirs {
		entries, _ := os.ReadDir(dir)
		for _, e := range entries {
			path := filepath.Join(dir, e.Name())
			isGo := filepath.Ext(path) == ".go"
			if e.IsDir() || !isGo && !cache.SemadexIsC(path) {
				continue
			}
			b, err := readFile(ctx, snapshot, path)
			if err != nil || isGo && !bytes.Contains(b, []byte(`"C"`)) {
				continue
			}
			uri := protocol.URIFromPath(path)
			if !isGo {
				out = append(out, cSource{uri, string(b)})
				continue
			}
			f, _ := parser.ParseFile(fset, path, b, parser.ParseComments|parser.SkipObjectResolution)
			if f == nil || !slices.ContainsFunc(f.Imports, func(s *ast.ImportSpec) bool { return s.Path.Value == `"C"` }) {
				continue
			}
			goFiles[uri] = f
			if g := cache.SemadexPreamble(f); g != nil {
				text := bytes.Repeat([]byte{' '}, len(b))
				for i, c := range b {
					if c == '\n' {
						text[i] = c
					}
				}
				for _, c := range g.List {
					at := fset.Position(c.Pos()).Offset
					end := at + len(c.Text)
					if strings.HasPrefix(c.Text, "/*") {
						end -= 2
					}
					copy(text[at+2:end], b[at+2:end])
				}
				out = append(out, cSource{uri, string(text)})
			}
		}
	}
	return out, goFiles, fset
}

// linked returns the folders of the packages that see the C name, and of its declarations.
func (c *SemadexC) linked(ctx context.Context) (dirs []string, pkgs []*cache.Package, err error) {
	mps, err := c.snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, nil, err
	}
	own := filepath.Dir(c.pkg.CompiledGoFiles()[0].URI.Path())
	for _, pgf := range c.pkg.CompiledGoFiles() {
		if filepath.Ext(pgf.URI.Path()) == ".go" {
			own = pgf.URI.DirPath()
		}
	}
	shared := slices.ContainsFunc(c.Decls, func(l protocol.Location) bool { return !within(c.snapshot, l) || l.URI.DirPath() != own })
	var ids []metadata.PackageID
	for _, mp := range mps {
		if cache.SemadexUsesC(mp) && !mp.IsIntermediateTestVariant() && (mp.PkgPath == c.pkg.Metadata().PkgPath || shared) {
			ids = append(ids, mp.ID)
		}
	}
	pkgs, err = c.snapshot.TypeCheck(ctx, ids...)
	if err != nil {
		return nil, nil, err
	}
	seen := map[string]bool{own: true}
	for _, l := range c.Decls {
		if within(c.snapshot, l) {
			seen[l.URI.DirPath()] = true
		}
	}
	for _, pkg := range pkgs {
		for _, pgf := range pkg.CompiledGoFiles() {
			if filepath.Ext(pgf.URI.Path()) == ".go" {
				seen[pgf.URI.DirPath()] = true
			}
		}
	}
	return moremaps.KeySlice(seen), pkgs, nil
}

// A cUse is a place with the name.
type cUse struct {
	uri        protocol.DocumentURI
	start, end int
	prefix     string // of the word there, which stays
	inC        bool
}

// uses finds the name in the C code of folders and in the Go files there.
func (c *SemadexC) uses(ctx context.Context, dirs []string, pkgs []*cache.Package) (out []cUse, sources []cSource) {
	sources, goFiles, fset := cSources(ctx, c.snapshot, dirs)
	name := c.plain()
	for _, s := range sources {
		words := cWords(s.text)
		for i, w := range words {
			if w.text != name {
				continue
			}
			if c.field {
				inOffset := i >= 2 && words[i-2].text == "offsetof"
				if !w.member && !inOffset && !slices.ContainsFunc(c.Decls, func(l protocol.Location) bool { return l.URI == s.uri && c.declaredAt(ctx, l) == w.at }) {
					continue
				}
			} else if w.member {
				continue
			}
			out = append(out, cUse{s.uri, w.at, w.at + len(name), "", true})
		}
	}
	if c.field {
		seen := make(map[cUse]bool)
		for _, pkg := range pkgs {
			info := pkg.TypesInfo()
			for _, pgf := range pkg.CompiledGoFiles() {
				if filepath.Ext(pgf.URI.Path()) != ".go" {
					continue
				}
				for cur := range pgf.Cursor().Preorder((*ast.Ident)(nil)) {
					id := cur.Node().(*ast.Ident)
					word := strings.TrimPrefix(id.Name, "_")
					v, ok := info.Uses[id].(*types.Var)
					if word != name || !ok || !v.IsField() || filepath.Ext(pkg.FileSet().Position(v.Pos()).Filename) != "" || !c.owns(v) {
						continue
					}
					at := pgf.Tok.Offset(id.Pos())
					u := cUse{pgf.URI, at, at + len(id.Name), "", false}
					if !seen[u] {
						seen[u] = true
						out = append(out, u)
					}
				}
			}
		}
		return out, sources
	}
	names := inGo(name)
	for uri, f := range goFiles {
		ast.Inspect(f, func(n ast.Node) bool {
			if s, ok := n.(*ast.SelectorExpr); ok {
				if prefix, ok := names[s.Sel.Name]; ok {
					if x, ok := s.X.(*ast.Ident); ok && x.Name == "C" {
						at := fset.Position(s.Sel.Pos()).Offset
						out = append(out, cUse{uri, at, at + len(s.Sel.Name), prefix, false})
					}
				}
			}
			return true
		})
	}
	return out, sources
}

// declaredAt returns the offset of a declaration.
func (c *SemadexC) declaredAt(ctx context.Context, l protocol.Location) int {
	b, err := readFile(ctx, c.snapshot, l.URI.Path())
	if err != nil {
		return -1
	}
	at, _, err := protocol.NewMapper(l.URI, b).RangeOffsets(l.Range)
	if err != nil {
		return -1
	}
	return at
}

// owns reports whether a field that cgo wrote is this one. Each package has its own copy of the struct.
func (c *SemadexC) owns(v *types.Var) bool {
	return c.structure == "" || ownerOf(v) == c.structure
}

// ownerOf returns the text of the struct with a field, which is the same in all packages.
func ownerOf(v *types.Var) string {
	for _, name := range v.Pkg().Scope().Names() {
		if !strings.HasPrefix(name, "_Ctype_") {
			continue
		}
		if s, ok := v.Pkg().Scope().Lookup(name).Type().Underlying().(*types.Struct); ok {
			for f := range s.Fields() {
				if f == v {
					return types.TypeString(s, func(*types.Package) string { return "" })
				}
			}
		}
	}
	return ""
}

func (c *SemadexC) located(ctx context.Context, uses []cUse) (out []protocol.Location) {
	mappers := make(map[protocol.DocumentURI]*protocol.Mapper)
	for _, u := range uses {
		m := mappers[u.uri]
		if m == nil {
			b, err := readFile(ctx, c.snapshot, u.uri.Path())
			if err != nil {
				continue
			}
			m = protocol.NewMapper(u.uri, b)
			mappers[u.uri] = m
		}
		if loc, err := m.OffsetLocation(u.start, u.end); err == nil && !slices.Contains(out, loc) {
			out = append(out, loc)
		}
	}
	slices.SortFunc(out, protocol.CompareLocation)
	return out
}

// References returns the places with the name, in C code too. C code says nothing about the struct that
// a field is of, so places there that name another field of this name are among them.
func (c *SemadexC) References(ctx context.Context) ([]protocol.Location, error) {
	dirs, pkgs, err := c.linked(ctx)
	if err != nil {
		return nil, err
	}
	uses, _ := c.uses(ctx, dirs, pkgs)
	return c.located(ctx, uses), nil
}

// Renamable returns an error if the name can't be changed, whatever the new one is.
func (c *SemadexC) Renamable(ctx context.Context) error {
	name := c.plain()
	if cWord[name] {
		return fmt.Errorf("`%s` is a type of C", name)
	}
	if len(c.Decls) == 0 {
		return fmt.Errorf("the declaration of `%s` in C was not found", name)
	}
	for _, l := range c.Decls {
		if !within(c.snapshot, l) {
			return fmt.Errorf("`%s` is declared in C at %s:%d, outside this project", name, l.URI.Path(), l.Range.Start.Line+1)
		}
		if l.Range.Start == l.Range.End {
			return fmt.Errorf("a macro at %s:%d makes the name `%s`", l.URI.Path(), l.Range.Start.Line+1, name)
		}
	}
	return nil
}

var cKeywords = regexp.MustCompile(`^(auto|break|case|char|const|continue|default|do|double|else|enum|extern|float|for|goto|if|inline|int|long|register|restrict|return|short|signed|sizeof|static|struct|switch|typedef|union|unsigned|void|volatile|while|bool|true|false|alignas|alignof|constexpr|nullptr|static_assert|thread_local|typeof|_[A-Z].*)$`)

// Rename gives the C name another one, in C and in Go.
//
// Every word that is the name changes, so the C code means the same afterwards, as long as nothing had
// the new name before and no macro makes names or strings of words.
func (c *SemadexC) Rename(ctx context.Context, to string) ([]protocol.DocumentChange, error) {
	if err := c.Renamable(ctx); err != nil {
		return nil, err
	}
	name := c.plain()
	if to = strings.TrimPrefix(to, "C."); !regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`).MatchString(to) || cKeywords.MatchString(to) {
		return nil, fmt.Errorf("`%s` is not a name in C", to)
	}
	if !c.field && token.IsKeyword(to) {
		return nil, fmt.Errorf("Go can't write `C.%s`: `%s` is a word of Go", to, to)
	}
	dirs, pkgs, err := c.linked(ctx)
	if err != nil {
		return nil, err
	}
	uses, sources := c.uses(ctx, dirs, pkgs)
	place := func(uri protocol.DocumentURI, text string, at int) string {
		return fmt.Sprintf("%s:%d", uri.Path(), 1+strings.Count(text[:at], "\n"))
	}
	// All that the packages see, with system headers.
	seen, lines := make(map[string]bool), make(map[string][]string)
	for _, pkg := range append([]*cache.Package{c.pkg}, pkgs...) {
		for _, pgf := range pkg.CompiledGoFiles() {
			if dir := pgf.URI.DirPath(); filepath.Ext(pgf.URI.Path()) == ".go" && !seen[dir] {
				seen[dir] = true
				text, err := preprocess(ctx, dir, pkg)
				if err != nil {
					return nil, err
				}
				if c.field {
					if fields := slices.DeleteFunc(cDeclarations(text, "", name), func(d cDeclaration) bool { return d.kind != "field" }); len(fields) > 1 {
						return nil, fmt.Errorf("%d structs have a field `%s`, at %s:%d and %s:%d, and C code doesn't say which one it means", len(fields), name, fields[0].path, fields[0].line, fields[1].path, fields[1].line)
					}
				}
				for _, t := range cTokens(text, "") {
					if t.text == name && !c.written(ctx, dir, t, lines) {
						return nil, fmt.Errorf("a macro makes the name `%s` at %s:%d", name, t.path, t.line)
					}
					if t.text == to || t.text == "#define "+to {
						return nil, fmt.Errorf("`%s` is already a name in C, at %s:%d", to, t.path, t.line)
					}
				}
			}
		}
	}
	making := make(map[string]string) // macros that make names or strings -> place
	for _, s := range sources {
		for _, m := range cMakes.FindAllStringSubmatchIndex(s.text, -1) {
			making[s.text[m[2]:m[3]]] = place(s.uri, s.text, m[0])
		}
	}
	for _, s := range sources {
		for _, w := range cWords(s.text) {
			if w.text == to {
				return nil, fmt.Errorf("`%s` is already a name in C, at %s", to, place(s.uri, s.text, w.at))
			}
			if making[w.text] != "" {
				if args := arguments(s.text[w.at+len(w.text):]); args != "" && slices.ContainsFunc(cWords(args), func(a cWordAt) bool { return a.text == name }) && making[w.text] != place(s.uri, s.text, w.at) {
					return nil, fmt.Errorf("%s gives `%s` to the macro `%s`, which makes a name or a string of it", place(s.uri, s.text, w.at), name, w.text)
				}
			}
		}
		if !c.field {
			for _, d := range cDeclarations(s.text, "", name) {
				if d.kind == "field" {
					return nil, fmt.Errorf("a struct has a field `%s` too, at %s:%d; rename that first", name, s.uri.Path(), d.line)
				}
			}
		}
	}
	// Someone has to compile it: a library that is there already keeps its names.
	if !c.field {
		declared, defined := cDeclaration{}, false
		for _, s := range sources {
			for _, d := range cDeclarations(s.text, s.uri.Path(), name) {
				if d.kind == "function" {
					declared = d
					defined = defined || d.body
				}
			}
		}
		if declared.kind != "" && !defined {
			return nil, fmt.Errorf("`%s` is only declared, at %s:%d: a library has it, or a file that is not C", name, declared.path, declared.line)
		}
	}
	if err := c.elsewhere(ctx, name, dirs); err != nil {
		return nil, err
	}
	edits := make(map[protocol.DocumentURI][]diff.Edit)
	for _, u := range uses {
		text := u.prefix + to
		if c.field && !u.inC && token.IsKeyword(to) {
			text = "_" + to
		}
		edits[u.uri] = append(edits[u.uri], diff.Edit{Start: u.start, End: u.end, New: text})
	}
	var out []protocol.DocumentChange
	for uri, list := range moremaps.Sorted(edits) {
		fh, err := c.snapshot.ReadFile(ctx, uri)
		if err != nil {
			return nil, err
		}
		b, err := fh.Content()
		if err != nil {
			return nil, err
		}
		diff.SortEdits(list)
		text, err := protocol.EditsFromDiffEdits(protocol.NewMapper(uri, b), list)
		if err != nil {
			return nil, err
		}
		out = append(out, protocol.DocumentChangeEdit(fh, text))
	}
	return out, nil
}

// written reports whether a word that the preprocessor put out stands in the source: at its line, below
// it for arguments of a macro on several lines, or in the text of a macro.
func (c *SemadexC) written(ctx context.Context, dir string, t cToken, lines map[string][]string) bool {
	path := t.path
	if !filepath.IsAbs(path) {
		path = filepath.Join(dir, path)
	}
	if lines[path] == nil {
		b, err := readFile(ctx, c.snapshot, path)
		if err != nil {
			return true
		}
		lines[path] = strings.Split(string(b), "\n")
	}
	all := lines[path]
	if t.line > len(all) || strings.Contains(strings.Join(all[t.line-1:min(t.line+10, len(all))], "\n"), t.text) {
		return true
	}
	// Another macro may have it in its text.
	for _, l := range all {
		if strings.Contains(l, t.text) && (strings.Contains(l, "define") || strings.HasSuffix(l, "\\")) {
			return true
		}
	}
	for _, l := range c.Decls {
		if b, err := readFile(ctx, c.snapshot, l.URI.Path()); err == nil {
			for line := range strings.SplitSeq(string(b), "\n") {
				if strings.Contains(line, "define") && slices.ContainsFunc(cWords(line), func(w cWordAt) bool { return w.text == t.text }) {
					return true
				}
			}
		}
	}
	return false
}

// cMakes finds macros that make a name with ## or a string with #.
var cMakes = regexp.MustCompile(`(?m)^[ \t]*#[ \t]*define[ \t]+(\w+)\([^)\n]*\)(?:[^\n#]|\\\n)*#`)

// arguments returns what follows in parentheses.
func arguments(text string) string {
	trimmed := strings.TrimLeft(text, " \t\r\n")
	if !strings.HasPrefix(trimmed, "(") {
		return ""
	}
	depth := 0
	for i, c := range trimmed {
		switch c {
		case '(':
			depth++
		case ')':
			if depth--; depth == 0 {
				return trimmed[:i]
			}
		}
	}
	return ""
}

// elsewhere returns an error if other C code of the project, or assembly, has the name.
func (c *SemadexC) elsewhere(ctx context.Context, name string, dirs []string) error {
	word := regexp.MustCompile(`\b_?` + regexp.QuoteMeta(name) + `\b`)
	root := c.snapshot.View().Root().Path()
	return filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			if n := d.Name(); path != root && (strings.HasPrefix(n, ".") || n == "node_modules" || n == "testdata") {
				return fs.SkipDir
			}
			return nil
		}
		isC, isAsm, near := cache.SemadexIsC(path), slices.Contains([]string{".s", ".S", ".sx"}, filepath.Ext(path)), slices.Contains(dirs, filepath.Dir(path))
		if isC && near || !isC && !(isAsm && near) {
			return nil
		}
		b, err := readFile(ctx, c.snapshot, path)
		if err != nil {
			return nil
		}
		at := -1
		if isAsm {
			if m := word.FindIndex(b); m != nil && !c.field {
				at = m[0]
			}
		} else if !near {
			for _, w := range cWords(string(b)) {
				if w.text == name && (w.member == c.field) {
					at = w.at
					break
				}
			}
			// A name of its own, such as a static function, is something else.
			if at >= 0 && !c.field && !slices.ContainsFunc(c.Decls, func(l protocol.Location) bool { return strings.Contains(string(b), filepath.Base(l.URI.Path())) }) {
				at = -1
			}
		}
		if at >= 0 {
			return fmt.Errorf("%s:%d has `%s` too, and is compiled apart from this package; change it by hand", path, 1+bytes.Count(b[:at], []byte("\n")), name)
		}
		return nil
	})
}
