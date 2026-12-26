// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"cmp"
	"context"
	"errors"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/golang"
	"golang.org/x/tools/gopls/internal/protocol"
)

func (s *server) findTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	return s.shapeTask(ctx, cwd, args, false)
}

func (s *server) replaceTask(ctx context.Context, cwd string, args []string) (*taskAnswer, error) {
	return s.shapeTask(ctx, cwd, args, true)
}

type foundItem struct {
	File    string `json:"file"`
	Line    int    `json:"line"`
	Column  int    `json:"column"`
	Text    string `json:"text"`
	New     string `json:"new,omitempty"`
	Refused string `json:"refused,omitempty"`
}

func (s *server) shapeTask(ctx context.Context, cwd string, args []string, replaces bool) (*taskAnswer, error) {
	var plain, below []string
	at, apply := "", false
	for i := 0; i < len(args); i++ {
		switch a := args[i]; {
		case a == "--at" && i+1 < len(args):
			i++
			at = args[i]
		case strings.HasPrefix(a, "--at="):
			at = a[len("--at="):]
		case a == "--apply" && replaces:
			apply = true
		case strings.HasPrefix(a, "--"):
			return nil, fmt.Errorf("unknown option %s; use %s", a, map[bool]string{false: "'PATTERN' [PATH..] [--at FILE]", true: "'PATTERN' 'NEW' [PATH..] [--at FILE] [--apply]"}[replaces])
		default:
			plain = append(plain, a)
		}
	}
	if len(plain) == 0 {
		return nil, errors.New("write a pattern in single quotes, such as '$a.Close()'")
	}
	pattern := plain[0]
	plain = plain[1:]
	var to *string
	if replaces {
		if len(plain) == 0 {
			return nil, errors.New("write what replaces it, such as 'errors.Is($a, $b)', or '' to take statements out")
		}
		to = &plain[0]
		plain = plain[1:]
	}
	absolute := func(p string) string {
		if !filepath.IsAbs(p) {
			p = filepath.Join(cwd, p)
		}
		return filepath.Clean(p)
	}
	for _, p := range plain {
		p = absolute(p)
		if _, err := os.Stat(p); err != nil {
			return nil, fmt.Errorf("%w; put a pattern in single quotes", err)
		}
		below = append(below, p)
	}
	shape, err := golang.SemadexNewShape(pattern, to)
	if err != nil {
		return nil, err
	}
	views := s.usualViews()
	if len(views) == 0 {
		return nil, errors.New("no Go project is open")
	}
	if at != "" {
		uri := protocol.URIFromPath(absolute(at))
		_, snapshot, release, err := s.session.FileOf(ctx, uri)
		if err != nil {
			return nil, err
		}
		err = shape.At(ctx, snapshot, uri)
		release()
		if err != nil {
			return nil, err
		}
	}

	seen := make(map[protocol.DocumentURI]bool)
	asked := func(uri protocol.DocumentURI) bool {
		path := uri.Path()
		return !seen[uri] && (len(below) == 0 || slices.ContainsFunc(below, func(b string) bool { return path == b || strings.HasPrefix(path, b+string(filepath.Separator)) }))
	}
	var found []golang.SemadexFound
	var changes []protocol.DocumentChange
	search := func(snapshot *cache.Snapshot, want func(protocol.DocumentURI) bool) error {
		here, change, err := shape.Search(ctx, snapshot, want)
		for _, f := range here {
			seen[f.URI] = true
		}
		found, changes = append(found, here...), append(changes, change...)
		return err
	}
	where, err := s.everywhere(ctx, func(uri protocol.DocumentURI, content []byte) bool { return asked(uri) && shape.Wanted(content) }, func(snapshot *cache.Snapshot, only func(protocol.DocumentURI) bool) error {
		return search(snapshot, func(uri protocol.DocumentURI) bool { return only(uri) && asked(uri) })
	})
	if err != nil {
		return nil, err
	}
	defer where.release()
	root := views[0].Root().Path()
	return s.shapeAnswer(ctx, root, pattern, replaces, apply, found, changes, where)
}

func (s *server) shapeAnswer(ctx context.Context, root, pattern string, replaces, apply bool, found []golang.SemadexFound, changes []protocol.DocumentChange, where *searched) (*taskAnswer, error) {
	slices.SortStableFunc(found, func(a, b golang.SemadexFound) int { return cmp.Compare(a.URI, b.URI) })
	// A name can mean several packages. To look at them all is fine, to change them isn't.
	means := make(map[string]map[string]int)
	for _, f := range found {
		for name, path := range f.Means {
			if means[name] == nil {
				means[name] = make(map[string]int)
			}
			means[name][path]++
		}
	}
	var several []string
	for _, name := range slices.Sorted(maps.Keys(means)) {
		if len(means[name]) < 2 {
			continue
		}
		paths := slices.SortedFunc(maps.Keys(means[name]), func(a, b string) int {
			return cmp.Or(cmp.Compare(means[name][b], means[name][a]), cmp.Compare(a, b))
		})
		for i, path := range paths {
			if i == 8 {
				several = append(several, fmt.Sprintf("  and %d more", len(paths)-i))
				break
			}
			f := found[slices.IndexFunc(found, func(f golang.SemadexFound) bool { return f.Means[name] == path })]
			several = append(several, fmt.Sprintf("  --at %s: `%s` is %s, %s", relative(root, f.URI.Path()), name, path, plural(means[name][path], "place", "places")))
		}
	}
	if len(several) > 0 && replaces {
		return nil, fmt.Errorf("a name can mean several things here; choose one\n%s", strings.Join(several, "\n"))
	}

	var text strings.Builder
	items := []foundItem{}
	files := make(map[protocol.DocumentURI]bool)
	var refused []foundItem
	generated := 0
	repeated, dropped := make(map[string]int), make(map[string]int)
	for _, f := range found {
		item := foundItem{File: relative(root, f.URI.Path()), Line: f.Line, Column: f.Column, Text: f.Text, New: f.New, Refused: f.Refused}
		if f.Refused != "" {
			if n := len(refused); n > 0 && refused[n-1].File == item.File && refused[n-1].Line == item.Line && refused[n-1].Column == item.Column {
				continue // x + y in x + y + z
			}
			refused = append(refused, item)
			if f.Refused == golang.SemadexGenerated {
				generated++
			}
			continue
		}
		if f.Inside {
			continue // the one around it has the new text of both
		}
		for _, name := range f.Repeated {
			repeated[name]++
		}
		for _, name := range f.Dropped {
			dropped[name]++
		}
		files[f.URI] = true
		items = append(items, item)
		if len(items) > mostShown {
			continue
		}
		fmt.Fprintf(&text, "%s:%d:%d", item.File, item.Line, item.Column)
		if replaces {
			fmt.Fprintf(&text, "\n- %s\n", strings.ReplaceAll(f.Text, "\n", "\n- "))
			if f.New != "" {
				fmt.Fprintf(&text, "+ %s\n", strings.ReplaceAll(f.New, "\n", "\n+ "))
			}
		} else {
			first, _, more := strings.Cut(f.Text, "\n")
			if more {
				first += " …"
			}
			fmt.Fprintf(&text, "  %s\n", first)
		}
	}
	if n := len(items) - mostShown; n > 0 {
		fmt.Fprintf(&text, "… and %d more; name a file or folder, or take --json\n", n)
	}
	data := map[string]any{"count": len(items), "files": len(files), "matches": items}
	places := plural(len(items), "place", "places") + " in " + plural(len(files), "file", "files")
	switch {
	case len(items) == 0 && len(refused) == 0:
		fmt.Fprintf(&text, "no code like `%s`\n", pattern)
	case len(items) == 0:
		text.WriteString("nothing to replace\n")
	case !replaces:
		fmt.Fprintf(&text, "\n%s\n", places)
	default:
		bad, err := s.errorsAfter(ctx, root, changes, where)
		if err != nil {
			return nil, err
		}
		did, will := "\n"+places+"; `--apply` writes the changes", "would bring"
		if apply {
			for _, ch := range changes {
				uri := ch.TextDocumentEdit.TextDocument.URI
				if err := s.applyTo(ctx, uri, ch.TextDocumentEdit); err != nil {
					return nil, err
				}
			}
			did, will = "\nreplaced "+places, "brings"
			data["applied"] = true
		}
		fmt.Fprintln(&text, did)
		for _, name := range slices.Sorted(maps.Keys(repeated)) {
			fmt.Fprintf(&text, "`$%s` is in the new code more than once and calls something in %s, which then happens again\n", name, plural(repeated[name], "place", "places"))
		}
		for _, name := range slices.Sorted(maps.Keys(dropped)) {
			fmt.Fprintf(&text, "`$%s` isn't in the new code but calls something in %s, which then no longer happens\n", name, plural(dropped[name], "place", "places"))
		}
		if len(bad) == 0 {
			text.WriteString("no new errors\n")
		} else {
			fmt.Fprintf(&text, "it %s %s:\n", will, plural(len(bad), "error", "errors"))
			for i, e := range bad {
				if i == 20 {
					fmt.Fprintf(&text, "  and %d more\n", len(bad)-i)
					break
				}
				fmt.Fprintf(&text, "  %s\n", e)
			}
		}
		data["new_errors"] = slices.Concat([]string{}, bad)
	}
	if len(refused) > 0 {
		data["refused"] = refused
		fmt.Fprintf(&text, "left as they are (%d):\n", len(refused))
		if generated > 0 {
			fmt.Fprintf(&text, "  %d in generated files\n", generated)
		}
		shown := 0
		for _, r := range refused {
			if r.Refused == golang.SemadexGenerated {
				continue
			}
			if shown++; shown > mostShown {
				fmt.Fprintf(&text, "  and %d more\n", len(refused)-generated-mostShown)
				break
			}
			fmt.Fprintf(&text, "  %s:%d:%d  %s\n", r.File, r.Line, r.Column, r.Refused)
		}
	}
	if len(several) > 0 {
		fmt.Fprintf(&text, "a name means several things here; choose one with\n%s\n", strings.Join(several, "\n"))
	}
	if len(where.skipped) > 0 {
		fmt.Fprintf(&text, "not searched: files only for %s\n", strings.Join(where.skipped, ", "))
	}
	return &taskAnswer{len(items) > 0, text.String(), data}, nil
}

// searched is what [server.everywhere] went through.
type searched struct {
	snapshots []*cache.Snapshot // of the usual builds; their files stay as they were until release
	modules   []*cache.SemadexBuild
	skipped   []string // rare builds
	releases  []func()
}

func (w *searched) release() {
	for _, f := range w.releases {
		f()
	}
}

// everywhere calls do for the project as it is built here, for its other modules, and for the files
// that are only in other builds, as far as they are wanted. The files to look at are those that only
// accepts.
func (s *server) everywhere(ctx context.Context, wanted func(protocol.DocumentURI, []byte) bool, do func(snapshot *cache.Snapshot, only func(protocol.DocumentURI) bool) error) (_ *searched, err error) {
	w := &searched{}
	defer func() {
		if err != nil {
			w.release()
		}
	}()
	project := func(snapshot *cache.Snapshot) error {
		if err := do(snapshot, func(protocol.DocumentURI) bool { return true }); err != nil {
			return err
		}
		builds, err := s.session.SemadexOtherBuilds(ctx, snapshot, wanted)
		if err != nil {
			return err
		}
		slices.SortStableFunc(builds, func(a, b *cache.SemadexBuild) int { return len(b.Files) - len(a.Files) })
		for i, b := range builds {
			if i >= mostBuilds {
				w.skipped = append(w.skipped, describe(b))
				continue
			}
			if err := s.session.SemadexIn(ctx, b, func(other *cache.Snapshot) error {
				return do(other, func(uri protocol.DocumentURI) bool { return slices.Contains(b.Files, uri) })
			}); err != nil {
				return err
			}
		}
		return nil
	}
	views := s.usualViews()
	for _, v := range views {
		snapshot, release, err := v.Snapshot()
		if err != nil {
			return nil, err
		}
		w.releases = append(w.releases, release)
		w.snapshots = append(w.snapshots, snapshot)
		if err := project(snapshot); err != nil {
			return nil, err
		}
		others, err := s.session.SemadexOtherModules(ctx, v, views)
		if err != nil {
			return nil, err
		}
		for _, m := range others {
			if err := s.session.SemadexIn(ctx, m, project); err != nil {
				return nil, err
			}
			w.modules = append(w.modules, m)
		}
	}
	return w, nil
}

// errorsAfter returns the errors that changes bring to the project, in all builds.
func (s *server) errorsAfter(ctx context.Context, root string, changes []protocol.DocumentChange, where *searched) (out []string, _ error) {
	add := func(all []string, with string) {
		for _, e := range all {
			if !slices.ContainsFunc(out, func(o string) bool { return strings.HasPrefix(o, e) }) {
				out = append(out, e+with)
			}
		}
	}
	project := func(snapshot *cache.Snapshot) error {
		all, err := golang.SemadexNewErrors(ctx, snapshot, root, changes)
		if err != nil {
			return err
		}
		add(all, "")
		wanted, err := golang.SemadexAffected(ctx, snapshot, changes)
		if err != nil {
			return err
		}
		changed := func(uri protocol.DocumentURI, content []byte) bool {
			return wanted != nil && wanted(uri, content) || slices.ContainsFunc(changes, func(ch protocol.DocumentChange) bool { return ch.TextDocumentEdit.TextDocument.URI == uri })
		}
		builds, err := s.session.SemadexOtherBuilds(ctx, snapshot, changed)
		if err != nil {
			return err
		}
		for i, b := range builds {
			if i >= mostBuilds {
				break
			}
			if err := s.session.SemadexIn(ctx, b, func(other *cache.Snapshot) error {
				all, err := golang.SemadexNewErrors(ctx, other, root, changes)
				add(all, " with "+describe(b))
				return err
			}); err != nil {
				return err
			}
		}
		return nil
	}
	for _, snapshot := range where.snapshots {
		if err := project(snapshot); err != nil {
			return nil, err
		}
	}
	for _, m := range where.modules {
		if err := s.session.SemadexIn(ctx, m, project); err != nil {
			return nil, err
		}
	}
	return out, nil
}

// applyTo writes a changed file, unless it is no longer what was searched.
func (s *server) applyTo(ctx context.Context, uri protocol.DocumentURI, edit *protocol.TextDocumentEdit) error {
	src, err := os.ReadFile(uri.Path())
	if err != nil {
		return err
	}
	fh, err := s.session.ReadFile(ctx, uri)
	if err != nil {
		return err
	}
	if known, err := fh.Content(); err != nil || !bytes.Equal(known, src) {
		return fmt.Errorf("%s changed meanwhile; try again", uri.Path())
	}
	after, _, err := protocol.ApplyEdits(protocol.NewMapper(uri, src), protocol.AsTextEdits(edit.Edits))
	if err != nil {
		return err
	}
	return os.WriteFile(uri.Path(), after, 0o666)
}
