// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"fmt"
	"go/ast"
	"go/build"
	"go/token"
	"go/types"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/metadata"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A SemadexC is a C name that Go code uses, as in C.puts, or a field of a C struct.
//
// The Go type checker sees it in a file that cgo wrote, which is of no use to anybody. This finds the
// declaration in the C code: the C preprocessor puts together what the comment above import "C"
// includes, and a small scanner looks for the name in that.
type SemadexC struct {
	Name     string
	Decls    []protocol.Location // a function's body, if the package has it, comes first
	Text     string              // of the declaration
	Doc      string              // the comment above it
	Go       string              // what it is in Go
	pkg      *cache.Package
	snapshot *cache.Snapshot
	field    bool
}

// SemadexCAt returns the C name at a place in a Go file, or nil.
func SemadexCAt(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) (*SemadexC, error) {
	if b, err := fh.Content(); err != nil || !bytes.Contains(b, []byte(`"C"`)) {
		return nil, err
	}
	pkg, pgf, err := NarrowestPackageForFile(ctx, snapshot, fh.URI())
	if err != nil {
		return nil, err
	}
	start, end, err := pgf.RangePos(rng)
	if err != nil {
		return nil, err
	}
	cur, ok := pgf.Cursor().FindByPos(start, end)
	if !ok {
		return nil, nil
	}
	id, ok := cur.Node().(*ast.Ident)
	if !ok {
		return nil, nil
	}
	c := &SemadexC{Name: id.Name, pkg: pkg, snapshot: snapshot}
	owner := ""
	sel, ok := cur.Parent().Node().(*ast.SelectorExpr)
	if !ok || sel.Sel != id {
		return nil, nil
	}
	info := pkg.TypesInfo()
	if x, ok := sel.X.(*ast.Ident); !ok || x.Name != "C" || info.Uses[x] != nil && !is[*types.PkgName](info.Uses[x]) {
		v, ok := info.Uses[id].(*types.Var)
		if !ok || !v.IsField() || filepath.Ext(pkg.FileSet().Position(v.Pos()).Filename) != "" {
			return nil, nil
		}
		c.field = true
		c.Name = strings.TrimPrefix(id.Name, "_")
		if t := info.TypeOf(sel.X); t != nil {
			owner = regexp.MustCompile(`^.*_Ctype_(struct_|union_)?`).ReplaceAllString(types.TypeString(types.Unalias(t), nil), "")
		}
	}
	if tv := info.Types[sel]; tv.Type != nil {
		c.Go = types.TypeString(tv.Type, func(*types.Package) string { return "" })
		c.Go = strings.ReplaceAll(c.Go, "_Ctype_", "C.")
	}
	dir := filepath.Dir(pgf.URI.Path())
	text, err := preprocess(ctx, dir, pkg)
	if err != nil {
		return nil, err
	}
	kind, name := "", c.Name
	if cWord[name] {
		return c, nil
	}
	if !c.field {
		for _, k := range []string{"struct", "union", "enum"} {
			if tag, ok := strings.CutPrefix(name, k+"_"); ok {
				kind, name = k, tag
			}
		}
	}
	found := cDeclarations(text, "", name)
	found = slices.DeleteFunc(found, func(d cDeclaration) bool {
		return (d.kind == "field") != c.field || kind != "" && d.kind != kind || kind == "" && slices.Contains([]string{"struct", "union", "enum"}, d.kind)
	})
	if owned := slices.DeleteFunc(slices.Clone(found), func(d cDeclaration) bool { return d.owner != owner }); len(owned) > 0 {
		found = owned
	}
	// One declaration is enough, unless they are of different things.
	if len(found) > 1 && !c.field {
		found = found[:1]
	}
	if len(found) > 0 && found[0].kind == "function" && !found[0].body {
		for _, path := range cFiles(dir) {
			b, err := readFile(ctx, snapshot, path)
			if err != nil {
				continue
			}
			for _, d := range cDeclarations(string(b), path, name) {
				if d.kind == "function" && d.body {
					found = append([]cDeclaration{d}, found...)
				}
			}
		}
	}
	for _, d := range found {
		if !filepath.IsAbs(d.path) {
			d.path = filepath.Join(dir, d.path)
		}
		c.add(ctx, d, name)
	}
	return c, nil
}

// Go code writes some types in a word of their own, such as C.uint. They aren't declared anywhere.
var cWord = map[string]bool{
	"char": true, "schar": true, "uchar": true, "short": true, "ushort": true, "int": true, "uint": true, "long": true, "ulong": true,
	"longlong": true, "ulonglong": true, "float": true, "double": true, "complexfloat": true, "complexdouble": true, "void": true,
}

func readFile(ctx context.Context, snapshot *cache.Snapshot, path string) ([]byte, error) {
	fh, err := snapshot.ReadFile(ctx, protocol.URIFromPath(path))
	if err != nil {
		return nil, err
	}
	return fh.Content()
}

// add finds the name in the line of the declaration, and what is written around it.
func (c *SemadexC) add(ctx context.Context, d cDeclaration, name string) {
	b, err := readFile(ctx, c.snapshot, d.path)
	if err != nil {
		return
	}
	lines := strings.SplitAfter(string(b), "\n")
	if d.line < 1 || d.line > len(lines) {
		return
	}
	at := 0
	for _, l := range lines[:d.line-1] {
		at += len(l)
	}
	m := regexp.MustCompile(`\b` + regexp.QuoteMeta(name) + `\b`).FindStringIndex(lines[d.line-1])
	if m == nil {
		m = []int{0, 0}
	}
	loc, err := protocol.NewMapper(protocol.URIFromPath(d.path), b).OffsetLocation(at+m[0], at+m[1])
	if err != nil || slices.Contains(c.Decls, loc) {
		return
	}
	c.Decls = append(c.Decls, loc)
	if len(c.Decls) > 1 && c.Doc != "" {
		return
	}
	// The comment above, and the text up to its end.
	top := d.line - 1
	for top > 0 && d.kind != "macro" && d.kind != "field" && strings.TrimSpace(lines[top-1]) != "" && !strings.ContainsAny(strings.TrimSpace(lines[top-1]), ";}#/") && d.line-top < 5 {
		top--
	}
	doc := top
	for doc > 0 {
		l := strings.TrimSpace(lines[doc-1])
		if strings.HasPrefix(l, "//") || strings.HasPrefix(l, "*") || strings.HasSuffix(l, "*/") && !strings.Contains(l, ";") || strings.HasPrefix(l, "/*") {
			doc--
			continue
		}
		break
	}
	var text strings.Builder
	for i := top; i < len(lines) && i < top+12; i++ {
		l := strings.TrimRight(lines[i], "\r\n")
		if d.kind == "function" && i >= d.line-1 {
			if before, _, ok := strings.Cut(l, "{"); ok {
				text.WriteString(strings.TrimRight(before, " ") + "\n")
				break
			}
		}
		text.WriteString(l + "\n")
		if i >= d.line-1 && (d.kind == "macro" && !strings.HasSuffix(l, `\`) || d.kind != "macro" && strings.Contains(l, ";") && (d.kind == "field" || strings.Count(text.String(), "{") <= strings.Count(text.String(), "}"))) {
			break
		}
	}
	if c.Text == "" {
		c.Text = strings.TrimRight(text.String(), "\n")
	}
	var comment []string
	for _, l := range lines[doc:top] {
		l = strings.TrimSpace(l)
		l = strings.TrimSuffix(strings.TrimPrefix(strings.TrimPrefix(strings.TrimPrefix(l, "/**"), "/*"), "//"), "*/")
		if l = strings.TrimSpace(strings.TrimLeft(l, "*")); l != "" {
			comment = append(comment, l)
		}
	}
	if c.Doc == "" {
		c.Doc = strings.Join(comment, "\n")
	}
}

func cFiles(dir string) (out []string) {
	entries, _ := os.ReadDir(dir)
	for _, e := range entries {
		if cache.SemadexIsC(e.Name()) && e.Type().IsRegular() {
			out = append(out, filepath.Join(dir, e.Name()))
		}
	}
	return out
}

// preambles returns the C code in the Go files of a package, each with its place.
func preambles(pkg *cache.Package) (out []struct {
	pgf  *parsego.File
	c    *ast.Comment
	text string
}) {
	for _, pgf := range pkg.CompiledGoFiles() {
		g := cache.SemadexPreamble(pgf.File)
		if g == nil {
			continue
		}
		for _, c := range g.List {
			// The marks become blanks, so that places stay the same.
			text := "  " + c.Text[2:]
			if strings.HasPrefix(c.Text, "/*") {
				text = text[:len(text)-2] + "  "
			}
			out = append(out, struct {
				pgf  *parsego.File
				c    *ast.Comment
				text string
			}{pgf, c, text})
		}
	}
	return out
}

var cgoLine = regexp.MustCompile(`(?m)^[ \t]*#cgo\b.*$`)

// preprocess runs the C preprocessor on the C code in a package.
func preprocess(ctx context.Context, dir string, pkg *cache.Package) (string, error) {
	var in strings.Builder
	for _, p := range preambles(pkg) {
		pos := p.pgf.Tok.PositionFor(p.c.Pos(), false)
		fmt.Fprintf(&in, "#line %d %s\n%s\n", pos.Line, strconv.Quote(pos.Filename), cgoLine.ReplaceAllString(p.text, ""))
	}
	env := exec.CommandContext(ctx, "go", "env", "CC", "CGO_CPPFLAGS", "CGO_CFLAGS")
	env.Dir = dir
	out, err := env.Output()
	if err != nil {
		return "", err
	}
	lines := strings.Split(string(out), "\n")
	cc := strings.Fields(lines[0])
	if len(cc) == 0 {
		return "", fmt.Errorf("there is no C compiler")
	}
	args := append(cc[1:], "-E", "-dD", "-I", dir)
	for _, l := range lines[1:] {
		args = append(args, strings.Fields(l)...)
	}
	if b, _ := build.ImportDir(dir, 0); b != nil {
		args = append(append(args, b.CgoCPPFLAGS...), b.CgoCFLAGS...)
		if len(b.CgoPkgConfig) > 0 {
			if out, err := exec.CommandContext(ctx, "pkg-config", append([]string{"--cflags"}, b.CgoPkgConfig...)...).Output(); err == nil {
				args = append(args, strings.Fields(string(out))...)
			}
		}
	}
	cmd := exec.CommandContext(ctx, cc[0], append(args, "-x", "c", "-")...)
	cmd.Dir = dir
	cmd.Stdin = strings.NewReader(in.String())
	var stderr strings.Builder
	cmd.Stderr = &stderr
	out, err = cmd.Output()
	if len(out) == 0 && err != nil {
		return "", fmt.Errorf("%s: %w: %s", cc[0], err, stderr.String())
	}
	return string(out), nil
}

type cDeclaration struct {
	kind  string // function, variable, typedef, macro, struct, union, enum, enumerator, field
	owner string // of a field: the struct or its typedef
	path  string
	line  int
	body  bool
}

type cToken struct {
	text string
	path string
	line int
	at   int // offset
}

// cTokens splits C code. Lines such as `# 12 "file.h"` say where what follows is from.
func cTokens(text, path string) (out []cToken) {
	line := 1
	fresh := true // whether only blanks came before on this line
	for i := 0; i < len(text); {
		c := text[i]
		rest := text[i:]
		switch {
		case c == '\n':
			line, fresh = line+1, true
			i++
			continue
		case c == ' ' || c == '\t' || c == '\r' || c == '\f' || c == '\v':
			i++
			continue
		case strings.HasPrefix(rest, "//"):
			for i < len(text) && text[i] != '\n' {
				i++
			}
			continue
		case strings.HasPrefix(rest, "/*"):
			n := strings.Index(rest[2:], "*/")
			if n < 0 {
				return out
			}
			line += strings.Count(rest[:n+4], "\n")
			i += n + 4
			continue
		case c == '#' && fresh:
			end := i
			for end < len(text) && text[end] != '\n' {
				if text[end] == '\\' && end+1 < len(text) && text[end+1] == '\n' {
					end++
				}
				end++
			}
			f := strings.Fields(strings.TrimPrefix(text[i:end], "#"))
			if len(f) >= 2 {
				if n, err := strconv.Atoi(f[0]); err == nil {
					if p, err := strconv.Unquote(f[1]); err == nil {
						line, path = n-1, p
					}
				} else if f[0] == "define" {
					name := f[1]
					if k := strings.IndexByte(name, '('); k > 0 {
						name = name[:k]
					}
					out = append(out, cToken{"#define " + name, path, line, i + strings.Index(text[i:end], name)})
				}
			}
			line += strings.Count(text[i:end], "\n")
			i = end
			continue
		case c == '"' || c == '\'':
			end := i + 1
			for end < len(text) && text[end] != c && text[end] != '\n' {
				if text[end] == '\\' {
					end++
				}
				end++
			}
			end = min(end+1, len(text))
			out = append(out, cToken{text[i:end], path, line, i})
			i = end
		case c == '_' || unicode.IsLetter(rune(c)) || c >= '0' && c <= '9':
			end := i
			for end < len(text) && (text[end] == '_' || text[end] >= '0' && text[end] <= '9' || unicode.IsLetter(rune(text[end]))) {
				end++
			}
			out = append(out, cToken{text[i:end], path, line, i})
			i = end
		default:
			out = append(out, cToken{text[i : i+1], path, line, i})
			i++
		}
		fresh = false
	}
	return out
}

// cDeclarations finds the declarations of a name.
func cDeclarations(text, path, name string) (out []cDeclaration) {
	tokens := cTokens(text, path)
	at := func(i int) string {
		if i >= 0 && i < len(tokens) {
			return tokens[i].text
		}
		return ""
	}
	type block struct {
		kind, tag string
		fields    []int // in out, waiting for the name after the brace
	}
	var blocks []block
	depth := 0  // of parentheses
	first := "" // word of the statement
	for i := 0; i < len(tokens); i++ {
		t := tokens[i]
		inside := ""
		if n := len(blocks); n > 0 {
			inside = blocks[n-1].kind
		}
		if first == "" {
			first = t.text
		}
		if macro, ok := strings.CutPrefix(t.text, "#define "); ok {
			if macro == name {
				out = append(out, cDeclaration{kind: "macro", path: t.path, line: t.line})
			}
			if first == t.text {
				first = ""
			}
			continue
		}
		switch t.text {
		case "(":
			depth++
			continue
		case ")":
			depth = max(depth-1, 0)
			continue
		case "{":
			b := block{kind: "code"}
			if strings.HasPrefix(at(i-1), `"`) && at(i-2) == "extern" {
				b.kind = "extern"
				first = ""
			}
			for j := 1; j <= 2; j++ {
				if k := at(i - j); k == "struct" || k == "union" || k == "enum" {
					b.kind = k
					if j == 2 {
						b.tag = at(i - 1)
					}
				}
			}
			if at(i-1) == "=" {
				b.kind = "value"
			}
			blocks = append(blocks, b)
			continue
		case "}":
			if len(blocks) == 0 {
				continue
			}
			b := blocks[len(blocks)-1]
			blocks = blocks[:len(blocks)-1]
			switch b.kind {
			case "struct", "union":
				if after := at(i + 1); b.tag == "" && after != ";" {
					for _, f := range b.fields {
						out[f].owner = after
					}
				}
			case "code", "extern":
				first = ""
			}
			continue
		case ";":
			if inside == "" || inside == "extern" {
				first = ""
			}
			continue
		}
		if t.text != name {
			continue
		}
		next, before := at(i+1), at(i-1)
		d := cDeclaration{path: t.path, line: t.line}
		switch inside {
		case "", "extern":
			switch {
			case before == "struct" || before == "union" || before == "enum":
				if next == "{" || next == ";" && first == before {
					d.kind = before
				}
			case first == "typedef":
				if depth == 0 && (next == ";" || next == "," || next == "[" || next == "(" && before != "(") || depth > 0 && before == "*" && next == ")" || depth == 0 && next == "__attribute__" {
					d.kind = "typedef"
				}
			case depth == 0 && next == "(":
				d.kind = "function"
				n := 0
				for j := i + 1; j < len(tokens); j++ {
					switch at(j) {
					case "(":
						n++
					case ")":
						n--
					case "{":
						d.body = n == 0
					}
					if n == 0 && (at(j) == ";" || at(j) == "{") {
						break
					}
				}
			case depth == 0 && slices.Contains([]string{";", "=", "[", ","}, next):
				d.kind = "variable"
			}
		case "enum":
			if before == "{" || before == "," {
				d.kind = "enumerator"
			}
		case "struct", "union":
			if slices.Contains([]string{";", ",", "[", ":", ")"}, next) {
				d.kind = "field"
				b := &blocks[len(blocks)-1]
				d.owner = b.tag
				b.fields = append(b.fields, len(out))
			}
		}
		if d.kind != "" {
			out = append(out, d)
		}
	}
	return out
}

// References returns the places in the package, C files included, with the name.
func (c *SemadexC) References(ctx context.Context) (out []protocol.Location, err error) {
	if c.field {
		return nil, fmt.Errorf("usages of the fields of C structs can't be told")
	}
	seen := make(map[protocol.Location]bool)
	add := func(loc protocol.Location, err error) {
		if err == nil && !seen[loc] {
			seen[loc] = true
			out = append(out, loc)
		}
	}
	name := c.Name
	for _, k := range []string{"struct_", "union_", "enum_"} {
		name = strings.TrimPrefix(name, k)
	}
	mps, err := c.snapshot.WorkspaceMetadata(ctx)
	if err != nil {
		return nil, err
	}
	var ids []metadata.PackageID
	for _, mp := range mps {
		if cache.SemadexUsesC(mp) && !mp.IsIntermediateTestVariant() && (mp.PkgPath == c.pkg.Metadata().PkgPath || slices.ContainsFunc(c.Decls, func(l protocol.Location) bool {
			return !within(c.snapshot, l) || l.URI.DirPath() != c.pkg.Metadata().GoFiles[0].DirPath()
		})) {
			ids = append(ids, mp.ID)
		}
	}
	pkgs, err := c.snapshot.TypeCheck(ctx, ids...)
	if err != nil {
		return nil, err
	}
	dirs := make(map[string]bool)
	for _, pkg := range pkgs {
		for _, pgf := range pkg.CompiledGoFiles() {
			if filepath.Ext(pgf.URI.Path()) != "" {
				dirs[pgf.URI.DirPath()] = true
				ast.Inspect(pgf.File, func(n ast.Node) bool {
					if s, ok := n.(*ast.SelectorExpr); ok && s.Sel.Name == c.Name {
						if x, ok := s.X.(*ast.Ident); ok && x.Name == "C" {
							add(pgf.NodeLocation(s.Sel))
						}
					}
					return true
				})
			}
		}
		for _, p := range preambles(pkg) {
			for _, t := range cTokens(p.text, "") {
				if t.text == name || t.text == "#define "+name {
					add(p.pgf.PosLocation(p.c.Pos()+token.Pos(t.at), p.c.Pos()+token.Pos(t.at+len(name))))
				}
			}
		}
	}
	for dir := range dirs {
		for _, path := range cFiles(dir) {
			b, err := readFile(ctx, c.snapshot, path)
			if err != nil {
				continue
			}
			m := protocol.NewMapper(protocol.URIFromPath(path), b)
			for _, t := range cTokens(string(b), path) {
				if t.text == name || t.text == "#define "+name {
					add(m.OffsetLocation(t.at, t.at+len(name)))
				}
			}
		}
	}
	slices.SortFunc(out, protocol.CompareLocation)
	return out, nil
}

func within(snapshot *cache.Snapshot, l protocol.Location) bool {
	return strings.HasPrefix(l.URI.Path(), snapshot.View().Root().Path()+string(filepath.Separator))
}
