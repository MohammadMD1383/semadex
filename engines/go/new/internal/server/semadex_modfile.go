// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"golang.org/x/mod/modfile"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// A modLine is a line of go.mod or go.work that says something, as in `require example.com/lib v1.2.3`.
type modLine struct {
	verb string
	args []string
	line *modfile.Line
	note string // the comment behind it
}

func modLines(syntax *modfile.FileSyntax) (out []modLine) {
	add := func(verb string, args []string, l *modfile.Line) {
		m := modLine{verb: verb, line: l}
		for _, a := range args {
			m.args = append(m.args, strings.Trim(a, "\"`"))
		}
		for _, c := range l.Suffix {
			m.note += " " + c.Token
		}
		out = append(out, m)
	}
	for _, stmt := range syntax.Stmt {
		switch stmt := stmt.(type) {
		case *modfile.Line:
			if len(stmt.Token) > 0 {
				add(stmt.Token[0], stmt.Token[1:], stmt)
			}
		case *modfile.LineBlock:
			for _, l := range stmt.Line {
				add(stmt.Token[0], l.Token, l)
			}
		}
	}
	return out
}

func parseModLines(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle) ([]modLine, *protocol.Mapper, error) {
	if snapshot.FileKind(fh) == file.Work {
		w, err := snapshot.ParseWork(ctx, fh)
		if w == nil || w.File == nil {
			return nil, nil, err
		}
		return modLines(w.File.Syntax), w.Mapper, nil
	}
	m, err := snapshot.ParseMod(ctx, fh)
	if m == nil || m.File == nil {
		return nil, nil, err
	}
	return modLines(m.File.Syntax), m.Mapper, nil
}

// modSymbols is the outline of go.mod and go.work.
func modSymbols(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle) ([]protocol.DocumentSymbol, error) {
	lines, mapper, err := parseModLines(ctx, snapshot, fh)
	if err != nil {
		return nil, err
	}
	var out []protocol.DocumentSymbol
	for _, l := range lines {
		start, end := l.line.Span()
		rng, err := mapper.OffsetRange(start.Byte, end.Byte)
		if err != nil {
			return nil, err
		}
		s := protocol.DocumentSymbol{Name: strings.Join(l.args, " "), Kind: protocol.Package, Detail: l.verb, Range: rng, SelectionRange: rng}
		switch {
		case len(l.args) == 0:
			continue
		case l.verb == "module":
			s.Kind = protocol.Module
		case l.verb == "go" || l.verb == "toolchain" || l.verb == "godebug":
			s.Kind = protocol.Constant
		case l.verb == "require" || l.verb == "exclude":
			s.Name, s.Detail = l.args[0], l.verb+" "+strings.Join(l.args[1:], " ")+l.note
		case l.verb == "replace":
			from, to, _ := strings.Cut(s.Name, " => ")
			s.Name, s.Detail = from, "replace by "+to
		}
		out = append(out, s)
	}
	return out, nil
}

// modDefinition goes from a line of go.mod or go.work to the go.mod of what it names.
func modDefinition(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) ([]protocol.Location, error) {
	lines, mapper, err := parseModLines(ctx, snapshot, fh)
	if err != nil {
		return nil, err
	}
	at, _, err := mapper.RangeOffsets(rng)
	if err != nil {
		return nil, err
	}
	dir := filepath.Dir(fh.URI().Path())
	for _, l := range lines {
		start, end := l.line.Span()
		if at < start.Byte || at > end.Byte || len(l.args) == 0 {
			continue
		}
		local := func(p string) string {
			if !filepath.IsAbs(p) {
				p = filepath.Join(dir, filepath.FromSlash(p))
			}
			return filepath.Join(p, "go.mod")
		}
		name := l.args[0]
		switch l.verb {
		case "module":
			return moduleLine(ctx, snapshot, fh.URI().Path())
		case "use":
			return moduleLine(ctx, snapshot, local(name))
		case "require", "exclude", "tool", "ignore":
		case "replace":
			before, after, _ := strings.Cut(string(mapper.Content[start.Byte:end.Byte]), "=>")
			if at-start.Byte > len(before) || strings.HasPrefix(strings.TrimSpace(after), ".") {
				if to := strings.Fields(after); len(to) == 1 {
					return moduleLine(ctx, snapshot, local(strings.Trim(to[0], "\"`")))
				}
			}
		default:
			return nil, fmt.Errorf("nothing is defined for `%s`", l.verb)
		}
		if l.verb == "tool" || l.verb == "ignore" {
			if l.verb == "ignore" {
				return nil, fmt.Errorf("`%s` is a folder that Go leaves out", name)
			}
			out, err := output(ctx, dir, "go", "list", "-mod=readonly", "-f", "{{.Dir}}\n{{range .GoFiles}}{{.}}\n{{end}}", name)
			if err != nil {
				return nil, err
			}
			if found := strings.Fields(string(out)); len(found) > 1 {
				return []protocol.Location{{URI: protocol.URIFromPath(filepath.Join(found[0], found[1]))}}, nil
			}
			return nil, fmt.Errorf("`%s` has no Go files", name)
		}
		for _, p := range snapshot.MetadataGraph().Packages {
			if m := p.Module; m != nil && m.Path == name && m.GoMod != "" {
				if m.Replace != nil && m.Replace.GoMod != "" {
					m = m.Replace
				}
				if own := filepath.Join(m.Dir, "go.mod"); m.Dir != "" && exists(own) {
					return moduleLine(ctx, snapshot, own) // next to its code
				}
				return moduleLine(ctx, snapshot, m.GoMod)
			}
		}
		out, err := output(ctx, dir, "go", "list", "-mod=readonly", "-m", "-f", "{{with .Replace}}{{.Dir}}{{else}}{{.Dir}}{{end}}\n{{.GoMod}}", name)
		if err != nil {
			return nil, err
		}
		folder, found, _ := strings.Cut(strings.TrimSpace(string(out)), "\n")
		if own := filepath.Join(folder, "go.mod"); folder != "" && exists(own) {
			found = own
		}
		if found == "" {
			return nil, fmt.Errorf("`%s` is not downloaded; `run install` does that", name)
		}
		return moduleLine(ctx, snapshot, found)
	}
	return nil, nil
}

func exists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}

// moduleLine returns where a go.mod names its module.
func moduleLine(ctx context.Context, snapshot *cache.Snapshot, path string) ([]protocol.Location, error) {
	if !exists(path) {
		return nil, fmt.Errorf("there is no %s", path)
	}
	fh, err := snapshot.ReadFile(ctx, protocol.URIFromPath(path))
	if err != nil {
		return nil, err
	}
	m, err := snapshot.ParseMod(ctx, fh)
	if m == nil || m.File == nil || m.File.Module == nil {
		if err == nil {
			err = fmt.Errorf("%s names no module", path)
		}
		return nil, err
	}
	start, end := m.File.Module.Syntax.Span()
	loc, err := m.Mapper.OffsetLocation(start.Byte, end.Byte)
	return []protocol.Location{loc}, err
}
