// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"bytes"
	"context"
	"fmt"
	"go/ast"
	"go/format"
	"go/parser"
	"go/token"
	"go/types"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"unicode"

	"github.com/fatih/gomodifytags/modifytags"
	"golang.org/x/tools/go/ast/edge"
	"golang.org/x/tools/go/ast/inspector"
	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/cache/parsego"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
	"golang.org/x/tools/gopls/internal/protocol/command"
	"golang.org/x/tools/internal/astutil"
	"golang.org/x/tools/internal/diff"
	"golang.org/x/tools/internal/imports"
	"golang.org/x/tools/internal/moremaps"
	"golang.org/x/tools/internal/refactor"
	"golang.org/x/tools/internal/refactor/inline"
	"golang.org/x/tools/internal/typesinternal"
)

// A SemadexRefactoring is a refactoring that gopls lacks, or that it only does in a dialog with
// an editor. Its one parameter is a string that the user can change, NewName in the terms of
// semadex. It is the data of a code action, and comes back to have the edit computed.
type SemadexRefactoring struct {
	Op      string            `json:"semadex"`
	Loc     protocol.Location `json:"loc"`
	NewName *string           `json:"newName,omitempty"`

	title string
}

func (r SemadexRefactoring) Title() string { return r.title }

// ChangesUses reports whether the refactoring changes the uses of a declaration wherever they are.
func (r SemadexRefactoring) ChangesUses() bool {
	return r.Op == opSignature || r.Op == opInlineAll || r.Op == opMove ||
		r.Op == opToMethod || r.Op == opToFunction || r.Op == opParameters || r.Op == opEncapsulate || r.Op == opInvert
}

// Elsewhere returns the refactoring for a snapshot with another folder, from which it would read paths.
func (r SemadexRefactoring) Elsewhere(snapshot *cache.Snapshot) SemadexRefactoring {
	if r.Op == opMove && r.NewName != nil {
		if to := strings.TrimSpace(*r.NewName); strings.ContainsRune(to, '/') && !filepath.IsAbs(to) {
			to = filepath.Join(snapshot.Folder().Path(), to)
			r.NewName = &to
		}
	}
	return r
}

const (
	opSignature  = "refactor.rewrite.changeSignature"
	opDelete     = "refactor.delete.safe"
	opInlineAll  = "refactor.inline.all"
	opInterface  = "refactor.extract.interface"
	opImplement  = "refactor.rewrite.implementInterface"
	opNew        = "refactor.rewrite.constructor"
	opFunction   = "refactor.extract.function"
	opType       = "refactor.extract.type"
	opMove       = "refactor.move.moveDeclaration"
	opAddTags    = "refactor.rewrite.addTags"
	opRemoveTags = "refactor.rewrite.removeTags"

	opAddTest     = "refactor.rewrite.addTest"
	opToMethod    = "refactor.rewrite.toMethod"
	opToFunction  = "refactor.rewrite.toFunction"
	opParameters  = "refactor.rewrite.parameterStruct"
	opParameter   = "refactor.extract.parameter"
	opEncapsulate = "refactor.rewrite.encapsulate"
)

// declarationAt returns the name declared at a range. Whole lines count as the declaration that
// starts there.
func (f *changeFile) declarationAt(rng protocol.Range) (inspector.Cursor, *ast.Ident, bool) {
	defined := func(cur inspector.Cursor, id *ast.Ident) bool {
		return id.Name != "_" && f.pkg.TypesInfo().Defs[id] != nil
	}
	if cur, id, ok := f.identAt(rng); ok {
		return cur, id, defined(cur, id)
	}
	start, end, err := f.pgf.RangePos(rng)
	if err != nil {
		return inspector.Cursor{}, nil, false
	}
	for start < end && strings.ContainsAny(f.source(start, start+1), " \t\r\n") {
		start++
	}
	cur, ok := f.pgf.Cursor().FindByPos(start, start)
	if !ok {
		return inspector.Cursor{}, nil, false
	}
	named := func(cur inspector.Cursor, k edge.Kind) (inspector.Cursor, *ast.Ident, bool) {
		c := cur.ChildAt(k, -1)
		id := c.Node().(*ast.Ident)
		return c, id, defined(c, id)
	}
	for c := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.GenDecl)(nil), (*ast.TypeSpec)(nil), (*ast.ValueSpec)(nil), (*ast.Field)(nil)) {
		if f.line(c.Node().Pos()) != f.line(start) {
			continue
		}
		switch n := c.Node().(type) {
		case *ast.FuncDecl:
			if n.Body == nil || start < n.Body.Lbrace {
				return named(c, edge.FuncDecl_Name)
			}
		case *ast.TypeSpec:
			return named(c, edge.TypeSpec_Name)
		case *ast.GenDecl:
			if len(n.Specs) == 1 && n.Tok == token.TYPE {
				return named(c.ChildAt(edge.GenDecl_Specs, 0), edge.TypeSpec_Name)
			}
		}
	}
	return inspector.Cursor{}, nil, false
}

// SemadexRefactorings lists what can be done at a range.
func SemadexRefactorings(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) ([]SemadexRefactoring, error) {
	c := newChangeSet(ctx, snapshot)
	f, err := c.file(fh.URI())
	if err != nil {
		return nil, nil // syntax errors
	}
	var out []SemadexRefactoring
	add := func(op string, loc protocol.Location, param string, title string, args ...any) {
		out = append(out, SemadexRefactoring{op, loc, &param, fmt.Sprintf(title, args...)})
	}
	cur, id, ok := f.declarationAt(rng)
	if ok {
		loc, err := f.pgf.NodeLocation(id)
		if err != nil {
			return nil, err
		}
		plain := func(op, title string) {
			out = append(out, SemadexRefactoring{op, loc, nil, fmt.Sprintf(title, id.Name)})
		}
		obj := f.pkg.TypesInfo().Defs[id]
		if d, ok := funcDeclAt(f, loc.Range); ok {
			add(opSignature, loc, d.signatureText(), "Change signature of %s; give new parameters and results a value for existing code, as in `(id int, ctx context.Context = context.TODO()) (string, error = nil)`", id.Name)
			if cur.ParentEdgeKind() == edge.FuncDecl_Name && d.body != nil {
				if d.obj.Signature().Recv() == nil || d.obj.Signature().TypeParams().Len() == 0 { // else see refactor/inline
					plain(opInlineAll, "Inline every call of %s and delete it")
				}
				if testable(f, d.obj) {
					plain(opAddTest, "Write a test for %s, with a table for its cases")
				}
				if named, ok := firstOwn(f, d); ok {
					out = append(out, SemadexRefactoring{opToMethod, loc, nil, fmt.Sprintf("Make %s a method of %s", id.Name, named.Obj().Name())})
				}
				if recv := d.obj.Signature().Recv(); recv != nil {
					if _, ok := ownType(f, recv.Type()); ok {
						plain(opToFunction, "Make %s a function, with the receiver as its first parameter")
					}
				}
				if names := structured(d, oldSlots(f, d.typ.Params)); len(names) > 1 {
					add(opParameters, loc, structName(d)+": "+strings.Join(names, ", "), "Put parameters of %s into a struct, as in `Options: price, count`", id.Name)
				}
			}
		}
		if _, _, ok := encapsulated(f, cur, id); ok && (!id.IsExported() || tagBeside(cur) == "") {
			get := withFirst(id.Name, unicode.ToUpper)
			if id.IsExported() {
				add(opEncapsulate, loc, get+", Set"+get, "Hide the field %s behind a getter and a setter, everywhere", id.Name)
			} else {
				add(opEncapsulate, loc, get+", Set"+get, "Generate a getter and a setter for %s; give one name for only a getter", id.Name)
			}
		}
		if invertible(f, cur, obj) {
			add(opInvert, loc, opposite(id.Name), "Turn %s around: the opposite name for the opposite value, everywhere", id.Name)
		}
		if deletable(f, cur, obj) {
			plain(opDelete, "Delete %s, if nothing uses it")
		}
		if spec, ok := cur.Parent().Node().(*ast.TypeSpec); ok && spec.Name == id && f.topLevel(cur.Parent()) {
			if named, ok := types.Unalias(obj.Type()).(*types.Named); ok && !spec.Assign.IsValid() && !types.IsInterface(named) {
				if named.NumMethods() > 0 {
					add(opInterface, loc, id.Name+"Interface", "Extract an interface from %s; to choose methods, give `Name: Method, Method`", id.Name)
				}
				if !is[*types.Pointer](named.Underlying()) {
					add(opImplement, loc, "fmt.Stringer", "Add the methods of an interface to %s", id.Name)
				}
				if s, ok := spec.Type.(*ast.StructType); ok {
					name := "New" + strings.ToUpper(id.Name[:1]) + id.Name[1:]
					if !id.IsExported() {
						name = "new" + name[3:]
					}
					add(opNew, loc, name, "Generate a constructor for %s; to choose fields, give `Name(field, field)`", id.Name)
					if s.Fields.NumFields() > 0 {
						add(opAddTags, loc, "json", "Add struct tags to %s, as in `json,yaml` or `json:omitempty camelcase` (or snakecase, lispcase, pascalcase, titlecase, keep)", id.Name)
						add(opRemoveTags, loc, "json", "Remove struct tags from %s", id.Name)
					}
				}
			}
		}
	}
	start, end, err := f.pgf.RangePos(rng)
	if err != nil {
		return nil, err
	}
	if cur, _, ok := f.expression(start, end); ok {
		loc := protocol.Location{URI: fh.URI(), Range: rng}
		if s, ok := cur.Node().(*ast.StructType); ok {
			if s.Fields.NumFields() > 0 && cur.ParentEdgeKind() != edge.TypeSpec_Type {
				add(opType, loc, "newType", "Extract type")
			}
		} else {
			add(opFunction, loc, "newFunction", "Extract function")
		}
	}
	if d, e, ok := f.value(start, end); ok {
		name, _ := varNameForType(types.Default(f.pkg.TypesInfo().TypeOf(e)))
		if name == "" || len(name) == 1 || name == "err" {
			name = "param"
		}
		add(opParameter, protocol.Location{URI: fh.URI(), Range: rng}, name, "Make this value a parameter of %s; every call passes what is here now", d.name.Name)
	}
	f.statementRefactorings(start, end, func(op, param, title string) {
		r := SemadexRefactoring{Op: op, Loc: protocol.Location{URI: fh.URI(), Range: rng}, title: title}
		if param != "" {
			r.NewName = &param
		}
		out = append(out, r)
	})
	// A whole declaration, or several, can move.
	loc := protocol.Location{URI: fh.URI(), Range: rng}
	var names []string
	if start != end || f.atHead(start) {
		names, _ = moveDeclTargets(f.pkg.TypesInfo(), f.pgf, start, end)
	}
	if len(names) == 0 && ok {
		if loc, err = f.pgf.NodeLocation(id); err != nil {
			return nil, err
		}
		names, _ = moveDeclTargets(f.pkg.TypesInfo(), f.pgf, id.Pos(), id.End())
	}
	if len(names) > 0 && !slices.Contains(names, "_") {
		dest := strings.ToLower(names[0][strings.LastIndex(names[0], ".")+1:])
		if isTest(fh.URI()) {
			dest = strings.TrimPrefix(dest, "test") + "_test"
		}
		dest += ".go"
		add(opMove, loc, dest, "Move %s to another file; a name without a folder stays in this package, else give a path from the project's root", strings.Join(names, ", "))
	}
	return out, nil
}

// atHead reports whether a cursor is at what a declaration begins with, not somewhere in its body.
func (f *changeFile) atHead(pos token.Pos) bool {
	for _, d := range f.pgf.File.Decls {
		if pos < d.Pos() || pos > d.End() {
			continue
		}
		switch d := d.(type) {
		case *ast.FuncDecl:
			return pos <= d.Type.End()
		case *ast.GenDecl:
			for _, s := range d.Specs {
				if s, ok := s.(*ast.TypeSpec); ok && s.Name.End() < pos && pos <= s.End() {
					return false
				}
			}
			return true
		}
	}
	return false
}

func (f *changeFile) topLevel(spec inspector.Cursor) bool {
	return spec.Parent().Parent().Node() == f.pgf.File
}

// SemadexRefactor computes the edits of a refactoring.
func SemadexRefactor(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, r SemadexRefactoring) ([]protocol.DocumentChange, error) {
	param := ""
	if r.NewName != nil {
		param = strings.TrimSpace(*r.NewName)
	}
	c := newChangeSet(ctx, snapshot)
	switch r.Op {
	case opFunction, opType:
		f, err := c.file(fh.URI())
		if err != nil {
			return nil, err
		}
		start, end, err := f.pgf.RangePos(r.Loc.Range)
		if err != nil {
			return nil, err
		}
		cur, e, ok := f.expression(start, end)
		if !ok {
			return nil, fmt.Errorf("there is no expression here")
		}
		if err := f.fresh(param); err != nil {
			return nil, err
		}
		if r.Op == opType {
			return c.extractType(f, cur, e, param)
		}
		return c.extractExpression(f, cur, e, param)
	case opParameter:
		f, err := c.file(fh.URI())
		if err != nil {
			return nil, err
		}
		start, end, err := f.pgf.RangePos(r.Loc.Range)
		if err != nil {
			return nil, err
		}
		return c.introduceParameter(f, start, end, param)
	case opHandle, opSurround, opUnwrap, opToSwitch, opToIf, opMergeIf, opSplitIf:
		f, err := c.file(fh.URI())
		if err != nil {
			return nil, err
		}
		start, end, err := f.pgf.RangePos(r.Loc.Range)
		if err != nil {
			return nil, err
		}
		if r.Op == opSurround {
			return c.surround(f, start, end, param)
		}
		cur, ok := f.statementAt(start)
		if !ok {
			return nil, fmt.Errorf("there is no statement here")
		}
		if r.Op == opUnwrap {
			return c.unwrap(f, cur)
		}
		if s, ok := cur.Node().(*ast.SwitchStmt); ok && r.Op == opToIf {
			return c.switchToIf(f, s)
		}
		if s, ok := cur.Node().(*ast.IfStmt); ok {
			switch r.Op {
			case opToSwitch:
				return c.ifToSwitch(f, s)
			case opMergeIf:
				return c.mergeIf(f, s)
			case opSplitIf:
				return c.splitIf(f, s)
			}
		}
		return c.handleError(f, cur, param)
	case opAddTest:
		return c.addTest(fh, r.Loc)
	case opSignature:
		return SemadexChangeSignature(ctx, snapshot, r.Loc, param)
	case opMove:
		dest, err := c.destination(fh.URI(), param)
		if err != nil {
			return nil, err
		}
		if isTest(fh.URI()) && !isTest(dest) {
			return nil, fmt.Errorf("this is in a test, so give a file whose name ends in _test.go")
		}
		changes, _, err := MoveDeclaration(ctx, snapshot, fh, dest, []protocol.Location{r.Loc})
		if err != nil {
			return nil, err
		}
		return c.tidyMove(fh.URI(), dest, changes)
	case opAddTags, opRemoveTags:
		m, err := tagChange(param, r.Op == opRemoveTags)
		if err != nil {
			return nil, err
		}
		rng := r.Loc.Range
		f, err := c.file(fh.URI())
		if err != nil {
			return nil, err
		}
		cur, _, ok := f.identAt(rng)
		if !ok {
			return nil, fmt.Errorf("there is no struct here")
		}
		if spec, ok := cur.Parent().Node().(*ast.TypeSpec); ok {
			if rng, err = f.pgf.NodeRange(spec.Type); err != nil {
				return nil, err
			}
		}
		return ModifyTags(ctx, snapshot, fh, command.ModifyTagsArgs{URI: fh.URI(), Range: rng}, m)
	}
	f, err := c.file(r.Loc.URI)
	if err != nil {
		return nil, err
	}
	cur, id, ok := f.declarationAt(r.Loc.Range)
	if !ok {
		return nil, fmt.Errorf("nothing is declared here")
	}
	switch r.Op {
	case opDelete:
		return c.delete(f, cur, id)
	case opInlineAll:
		return c.inlineAll(f, cur, id)
	case opInvert:
		return c.invert(f, cur, id, param)
	case opEncapsulate:
		return c.encapsulate(f, cur, id, param)
	case opToMethod, opToFunction, opParameters:
		loc, err := f.pgf.NodeLocation(id)
		if err != nil {
			return nil, err
		}
		d, ok := funcDeclAt(f, loc.Range)
		if !ok || d.body == nil {
			return nil, fmt.Errorf("`%s` is not a function with a body", id.Name)
		}
		switch r.Op {
		case opToMethod:
			return c.toMethod(f, d)
		case opToFunction:
			return c.toFunction(f, cur, d)
		}
		return c.parameterStruct(f, cur, d, param)
	case opInterface:
		return c.extractInterface(f, cur, id, param)
	case opNew:
		return c.constructor(f, cur, id, param)
	case opImplement:
		iface, err := c.interfaceNamed(f, id, param)
		if err != nil {
			return nil, err
		}
		changes, err := ImplementInterface(ctx, snapshot, r.Loc, iface)
		if err == nil && len(changes) == 0 {
			err = fmt.Errorf("`%s` has all methods of `%s` already", id.Name, param)
		}
		return changes, err
	}
	return nil, fmt.Errorf("unknown refactoring %q", r.Op)
}

func (c *changeSet) destination(from protocol.DocumentURI, path string) (protocol.DocumentURI, error) {
	if !strings.HasSuffix(path, ".go") {
		return "", fmt.Errorf("give a .go file to move to, not `%s`", path)
	}
	switch {
	case filepath.IsAbs(path):
	case !strings.ContainsRune(path, '/'):
		path = filepath.Join(from.DirPath(), path)
	default:
		path = filepath.Join(c.snapshot.Folder().Path(), path)
	}
	return MoveDeclarationDest(path)
}

func isTest(uri protocol.DocumentURI) bool { return strings.HasSuffix(uri.Path(), "_test.go") }

// tidyMove formats what MoveDeclaration made, which leaves holes where things were.
//
// It also refuses to move a declaration out of a test together with others that the package itself
// needs: gopls then only looks at the package's tests for uses, not at the packages that import it.
func (c *changeSet) tidyMove(from, to protocol.DocumentURI, changes []protocol.DocumentChange) ([]protocol.DocumentChange, error) {
	created := make(map[protocol.DocumentURI]bool)
	for i, ch := range changes {
		if ch.CreateFile != nil {
			created[ch.CreateFile.URI] = true
		}
		if ch.TextDocumentEdit == nil {
			continue
		}
		uri := ch.TextDocumentEdit.TextDocument.URI
		if from.Dir() != to.Dir() && isTest(from) && !isTest(uri) && uri.Dir() == from.Dir() {
			return nil, fmt.Errorf("it needs declarations from %s, which would have to move with it; move those first", c.show(uri))
		}
		var src []byte
		fh, err := c.snapshot.ReadFile(c.ctx, uri)
		if err != nil {
			return nil, err
		}
		if !created[uri] {
			if src, err = fh.Content(); err != nil {
				return nil, err
			}
		}
		m := protocol.NewMapper(uri, src)
		after, _, err := protocol.ApplyEdits(m, protocol.AsTextEdits(ch.TextDocumentEdit.Edits))
		if err != nil {
			return nil, err
		}
		if !created[uri] {
			if before, err := format.Source(src); err != nil || !bytes.Equal(before, src) {
				continue // it wasn't formatted before
			}
		}
		after = emptyImport.ReplaceAll(after, []byte("\n"))
		if created[uri] {
			after, err = imports.Process(uri.Path(), after, &imports.Options{FormatOnly: true, Comments: true, TabIndent: true, TabWidth: 8})
		} else {
			after, err = format.Source(after)
		}
		if err != nil {
			return nil, fmt.Errorf("the result for %s would not parse: %v", c.show(uri), err)
		}
		if from.Dir() != to.Dir() && uri != to {
			// Gopls checks this for the package, but not for its tests.
			if name := unexportedOf(after, filepath.Base(to.DirPath())); name != "" {
				return nil, fmt.Errorf("%s uses `%s`, which is not exported; rename it first", c.show(uri), name)
			}
		}
		edits, err := protocol.EditsFromDiffEdits(m, diff.Bytes(src, after))
		if err != nil {
			return nil, err
		}
		changes[i] = protocol.DocumentChangeEdit(fh, edits)
	}
	return changes, nil
}

// unexportedOf finds a use of a name that a package keeps to itself.
func unexportedOf(src []byte, pkg string) (name string) {
	file, err := parser.ParseFile(token.NewFileSet(), "", src, 0)
	if err != nil {
		return ""
	}
	unresolved := make(map[*ast.Ident]bool)
	for _, id := range file.Unresolved {
		unresolved[id] = true
	}
	ast.Inspect(file, func(n ast.Node) bool {
		if s, ok := n.(*ast.SelectorExpr); ok {
			if x, ok := s.X.(*ast.Ident); ok && x.Name == pkg && unresolved[x] && !s.Sel.IsExported() {
				name = s.Sel.Name
			}
		}
		return true
	})
	return name
}

var emptyImport = regexp.MustCompile(`\nimport \(\s*\)\n`)

func tagChange(text string, remove bool) (*modifytags.Modification, error) {
	words := strings.Fields(text)
	if len(words) == 0 || len(words) > 2 || remove && len(words) > 1 {
		return nil, fmt.Errorf("give the tags, as in `json,yaml`, not `%s`", text)
	}
	m := &modifytags.Modification{Transform: modifytags.CamelCase, AddOptions: map[string][]string{}, RemoveOptions: map[string][]string{}}
	for tag := range strings.SplitSeq(words[0], ",") {
		name, option, has := strings.Cut(tag, ":")
		if _, err := sanitizeTags(name); err != nil || name == "" {
			return nil, fmt.Errorf("`%s` is not a tag", tag)
		}
		switch {
		case remove && has:
			m.RemoveOptions[name] = append(m.RemoveOptions[name], option)
		case remove:
			m.Remove = append(m.Remove, name)
		default:
			if !slices.Contains(m.Add, name) {
				m.Add = append(m.Add, name)
			}
			if has {
				m.AddOptions[name] = append(m.AddOptions[name], option)
			}
		}
	}
	if len(words) == 2 {
		t, ok := map[string]modifytags.Transform{"camelcase": modifytags.CamelCase, "snakecase": modifytags.SnakeCase, "lispcase": modifytags.LispCase,
			"pascalcase": modifytags.PascalCase, "titlecase": modifytags.TitleCase, "keep": modifytags.Keep}[words[1]]
		if !ok {
			return nil, fmt.Errorf("`%s` is not one of camelcase, snakecase, lispcase, pascalcase, titlecase, keep", words[1])
		}
		m.Transform = t
	}
	return m, nil
}

// interfaceNamed finds an interface by "Name", "pkg.Name", "full/path.Name", each with type
// arguments if need be.
func (c *changeSet) interfaceNamed(f *changeFile, near *ast.Ident, name string) (typesinternal.NamedOrAlias, error) {
	base, args, generic := strings.Cut(name, "[")
	var t types.Type
	if i := strings.LastIndexByte(base, '.'); i < 0 {
		_, obj := f.pkg.Types().Scope().LookupParent(base, token.NoPos)
		tn, ok := obj.(*types.TypeName)
		if !ok {
			return nil, fmt.Errorf("there is no interface `%s` in this package; for another one give `package.%s`", base, base)
		}
		t = tn.Type()
	} else {
		path := base[:i]
		if !strings.Contains(path, "/") {
			p, err := c.findPackage(f, path, base[i+1:])
			if err != nil {
				return nil, err
			}
			path = p
		}
		var err error
		if t, err = lookupType(c.ctx, c.snapshot, path+base[i:]); err != nil {
			if mp, _ := c.snapshot.NarrowestMetadataForPath(c.ctx, PackagePath(path)); mp == nil {
				return nil, fmt.Errorf("nothing in this project imports `%s` yet; import it in %s first", path, c.show(f.pgf.URI))
			}
			return nil, err
		}
	}
	na, ok := t.(typesinternal.NamedOrAlias)
	if !ok || !types.IsInterface(t) {
		return nil, fmt.Errorf("`%s` is not an interface", name)
	}
	if na.TypeParams().Len() > 0 {
		if !generic {
			return nil, fmt.Errorf("`%s` needs type arguments, as in `%s[int]`", name, name)
		}
		var list []types.Type
		for arg := range strings.SplitSeq(strings.TrimSuffix(args, "]"), ",") {
			tv, err := types.Eval(f.pkg.FileSet(), f.pkg.Types(), near.Pos(), strings.TrimSpace(arg))
			if err != nil || !tv.IsType() {
				return nil, fmt.Errorf("`%s` is not a type known in %s", arg, c.show(f.pgf.URI))
			}
			list = append(list, tv.Type)
		}
		inst, err := types.Instantiate(nil, t, list, true)
		if err != nil {
			return nil, err
		}
		na = inst.(typesinternal.NamedOrAlias)
	}
	if u := na.Underlying().(*types.Interface); !u.IsMethodSet() {
		return nil, fmt.Errorf("`%s` is a constraint; only interfaces of methods can be implemented", name)
	}
	return na, nil
}

// -- safe delete --

func deletable(f *changeFile, cur inspector.Cursor, obj types.Object) bool {
	switch obj := obj.(type) {
	case *types.Func, *types.Const:
		return true
	case *types.TypeName:
		return cur.ParentEdgeKind() == edge.TypeSpec_Name
	case *types.Var:
		return obj.IsField() && cur.ParentEdgeKind() == edge.Field_Names || cur.ParentEdgeKind() == edge.ValueSpec_Names
	}
	return false
}

func (c *changeSet) delete(f *changeFile, cur inspector.Cursor, id *ast.Ident) ([]protocol.DocumentChange, error) {
	info := f.pkg.TypesInfo()
	obj := info.Defs[id]
	fh, err := c.snapshot.ReadFile(c.ctx, f.pgf.URI)
	if err != nil {
		return nil, err
	}
	loc, err := f.pgf.NodeLocation(id)
	if err != nil {
		return nil, err
	}
	refs, err := References(c.ctx, c.snapshot, fh, loc.Range, false)
	if err != nil {
		return nil, err
	}
	if err := c.inTemplate(fmt.Sprintf("`%s` is still used in a template,", id.Name), loc); err != nil {
		return nil, err
	}
	// What goes away: ranges per file. Uses inside them don't count.
	type place struct {
		f          *changeFile
		start, end token.Pos
	}
	var gone []place
	remove := func(f *changeFile, edits []refactor.Edit) {
		for _, e := range edits {
			gone = append(gone, place{f, e.Pos, e.End})
		}
		f.apply(edits)
	}
	switch p := cur.Parent().Node().(type) {
	case *ast.FuncDecl:
		if p.Recv == nil && (id.Name == "init" || id.Name == "main" && f.pkg.Types().Name() == "main") {
			return nil, fmt.Errorf("Go itself calls `%s`", id.Name)
		}
		if p.Body == nil {
			return nil, fmt.Errorf("the body of `%s` is not Go code", id.Name)
		}
		for _, d := range docs(p.Doc) {
			if strings.HasPrefix(d, "//go:linkname") || strings.HasPrefix(d, "//export") {
				return nil, fmt.Errorf("`%s` is used from outside Go, see `%s`", id.Name, d)
			}
		}
		if p.Recv != nil {
			impl, err := Implementation(c.ctx, c.snapshot, fh, loc.Range)
			if err != nil {
				return nil, err
			}
			promoted, err := c.promoted(loc)
			if err != nil {
				return nil, err
			}
			if impl = append(impl, promoted...); len(impl) > 0 {
				return nil, fmt.Errorf("`%s` implements an interface method, at %s:%d", id.Name, c.show(impl[0].URI), impl[0].Range.Start.Line+1)
			}
		}
		remove(f, refactor.DeleteDecl(f.pgf.Tok, cur.Parent()))
	case *ast.TypeSpec:
		if !f.topLevel(cur.Parent()) {
			remove(f, refactor.DeleteSpec(f.pgf.Tok, cur.Parent()))
			break
		}
		// Methods go with their type.
		for _, g := range f.pkg.CompiledGoFiles() {
			for curDecl := range g.Cursor().Children() {
				decl, ok := curDecl.Node().(*ast.FuncDecl)
				if !ok || decl.Recv.NumFields() == 0 {
					continue
				}
				fn, _ := info.Defs[decl.Name].(*types.Func)
				if fn == nil {
					continue
				}
				if named := receiverType(fn); named != nil && named.Origin().Obj() == obj {
					gf, err := c.file(g.URI)
					if err != nil {
						return nil, err
					}
					// c.file may hold the same file in another package variant.
					start, _, err := gf.pgf.RangePos(mustRange(g, decl.Name))
					if err != nil {
						return nil, err
					}
					mcur, _ := gf.pgf.Cursor().FindByPos(start, start)
					remove(gf, refactor.DeleteDecl(gf.pgf.Tok, mcur.Parent()))
				}
			}
		}
		remove(f, refactor.DeleteSpec(f.pgf.Tok, cur.Parent()))
	case *ast.ValueSpec:
		decl := cur.Parent().Parent().Node().(*ast.GenDecl)
		if decl.Tok == token.CONST {
			for _, spec := range decl.Specs {
				v := spec.(*ast.ValueSpec)
				if len(v.Values) == 0 || countsOn(info, v) {
					if spec != decl.Specs[len(decl.Specs)-1] || p != spec || len(p.Names) > 1 {
						return nil, fmt.Errorf("deleting `%s` could change the values of the constants after it, which count on from each other", id.Name)
					}
				}
			}
		}
		for _, v := range p.Values {
			if hasEffects(info, v) {
				return nil, fmt.Errorf("the value of `%s` comes from a call, which would no longer happen", id.Name)
			}
		}
		remove(f, refactor.DeleteVar(f.pgf.Tok, info, cur))
	case *ast.Field:
		if _, ok := info.Defs[id].(*types.Var); ok {
			if err := c.unkeyed(f, obj, refs); err != nil {
				return nil, err
			}
			remove(f, refactor.DeleteStructField(cur))
			break
		}
		// An interface method.
		start, end := p.Pos(), p.End()
		if p.Doc != nil {
			start = p.Doc.Pos()
		}
		if p.Comment != nil {
			end = p.Comment.End()
		}
		remove(f, []refactor.Edit{{Pos: start, End: end}})
	default:
		return nil, fmt.Errorf("`%s` can't be deleted; for a parameter, change the signature", id.Name)
	}
	var used []string
	for _, r := range refs {
		g, err := c.file(r.URI)
		if err != nil {
			return nil, err
		}
		start, end, err := g.pgf.RangePos(r.Range)
		if err != nil {
			return nil, err
		}
		if !slices.ContainsFunc(gone, func(p place) bool { return p.f == g && p.start <= start && end <= p.end }) {
			used = append(used, c.at(g, start))
		}
	}
	if n := len(used); n > 0 {
		more := ""
		if n > 5 {
			used, more = used[:5], fmt.Sprintf(" and %d more", n-5)
		}
		return nil, fmt.Errorf("`%s` is still used at %s%s", id.Name, strings.Join(used, ", "), more)
	}
	return c.changes()
}

func receiverType(fn *types.Func) *types.Named {
	t := types.Unalias(fn.Signature().Recv().Type())
	if p, ok := t.(*types.Pointer); ok {
		t = types.Unalias(p.Elem())
	}
	named, _ := t.(*types.Named)
	return named
}

func docs(g *ast.CommentGroup) (out []string) {
	if g != nil {
		for _, c := range g.List {
			out = append(out, c.Text)
		}
	}
	return out
}

func mustRange(pgf *parsego.File, n ast.Node) protocol.Range {
	rng, err := pgf.NodeRange(n)
	if err != nil {
		panic(err) // the node is from this file
	}
	return rng
}

func countsOn(info *types.Info, spec *ast.ValueSpec) bool {
	iota := types.Universe.Lookup("iota")
	for _, v := range spec.Values {
		found := false
		ast.Inspect(v, func(n ast.Node) bool {
			if id, ok := n.(*ast.Ident); ok && info.Uses[id] == iota {
				found = true
			}
			return !found
		})
		if found {
			return true
		}
	}
	return false
}

// unkeyed refuses to delete a field of a struct that is written without field names somewhere,
// as in Point{1, 2}.
func (c *changeSet) unkeyed(f *changeFile, field types.Object, refs []protocol.Location) error {
	mp := f.pkg.Metadata()
	ids := []PackageID{mp.ID}
	if field.Exported() {
		rdeps, err := c.snapshot.ReverseDependencies(c.ctx, mp.ID, false)
		if err != nil {
			return err
		}
		for id := range rdeps {
			ids = append(ids, id)
		}
	}
	pkgs, err := c.snapshot.TypeCheck(c.ctx, ids...)
	if err != nil {
		return err
	}
	at := f.pkg.FileSet().Position(field.Pos())
	for _, p := range pkgs {
		for _, g := range p.CompiledGoFiles() {
			for cur := range g.Cursor().Preorder((*ast.CompositeLit)(nil)) {
				lit := cur.Node().(*ast.CompositeLit)
				if len(lit.Elts) == 0 || is[*ast.KeyValueExpr](lit.Elts[0]) {
					continue
				}
				t := p.TypesInfo().TypeOf(lit)
				if t == nil {
					continue
				}
				if ptr, ok := t.Underlying().(*types.Pointer); ok {
					t = ptr.Elem()
				}
				s, ok := t.Underlying().(*types.Struct)
				if !ok {
					continue
				}
				for v := range s.Fields() {
					if v.Name() == field.Name() && p.FileSet().Position(v.Pos()) == at {
						return fmt.Errorf("%s:%d gives the fields without names, `%s` among them", c.show(g.URI), g.Tok.Line(lit.Pos()), field.Name())
					}
				}
			}
		}
	}
	return nil
}

// -- inline everywhere --

func (c *changeSet) inlineAll(f *changeFile, cur inspector.Cursor, id *ast.Ident) ([]protocol.DocumentChange, error) {
	decl, ok := cur.Parent().Node().(*ast.FuncDecl)
	if !ok || decl.Body == nil {
		return nil, fmt.Errorf("`%s` is not a function with a body", id.Name)
	}
	fh, err := c.snapshot.ReadFile(c.ctx, f.pgf.URI)
	if err != nil {
		return nil, err
	}
	loc, err := f.pgf.NodeLocation(id)
	if err != nil {
		return nil, err
	}
	if decl.Recv != nil {
		impl, err := Implementation(c.ctx, c.snapshot, fh, loc.Range)
		if err != nil {
			return nil, err
		}
		if len(impl) > 0 {
			return nil, fmt.Errorf("`%s` implements an interface method, at %s:%d", id.Name, c.show(impl[0].URI), impl[0].Range.Start.Line+1)
		}
	}
	refs, err := References(c.ctx, c.snapshot, fh, loc.Range, false)
	if err != nil {
		return nil, err
	}
	if len(refs) == 0 {
		return nil, fmt.Errorf("nothing calls `%s`", id.Name)
	}
	for _, r := range refs {
		g, err := c.file(r.URI)
		if err != nil {
			return nil, err
		}
		rcur, _, ok := g.identAt(r.Range)
		if !ok {
			return nil, fmt.Errorf("%s:%d uses `%s` in a way that can't be changed", c.show(r.URI), r.Range.Start.Line+1, id.Name)
		}
		if g == f && rcur.Node().Pos() >= decl.Pos() && rcur.Node().End() <= decl.End() {
			return nil, fmt.Errorf("`%s` calls itself", id.Name)
		}
		for rcur.ParentEdgeKind() == edge.SelectorExpr_Sel || rcur.ParentEdgeKind() == edge.IndexExpr_X || rcur.ParentEdgeKind() == edge.IndexListExpr_X || rcur.ParentEdgeKind() == edge.ParenExpr_X {
			rcur = rcur.Parent()
		}
		if rcur.ParentEdgeKind() != edge.CallExpr_Fun {
			return nil, fmt.Errorf("%s uses `%s` as a value, not in a call; change that place first", c.at(g, rcur.Node().Pos()), id.Name)
		}
	}
	logf := logger(c.ctx, "inline all", false)
	callee, err := inline.AnalyzeCallee(logf, f.pkg.FileSet(), f.pkg.Types(), f.pkg.TypesInfo(), decl, f.pgf.Src)
	if err != nil {
		return nil, fmt.Errorf("`%s` can't be inlined: %v", id.Name, err)
	}
	after, err := inlineAllCalls(c.ctx, c.snapshot, f.pkg, f.pgf, decl, callee, nil, &inline.Options{Logf: logf})
	if err != nil {
		return nil, err
	}
	// Then take the declaration out of what inlining left.
	src := f.pgf.Src
	if s, ok := after[f.pgf.URI]; ok {
		src = s
	}
	pgf, errs := parsego.Parse(c.ctx, token.NewFileSet(), f.pgf.URI, src, parsego.Full, false)
	if len(errs) > 0 || pgf.Fixed() {
		return nil, fmt.Errorf("the result for %s would not parse", c.show(f.pgf.URI))
	}
	found := false
	for curDecl := range pgf.Cursor().Children() {
		d, ok := curDecl.Node().(*ast.FuncDecl)
		if !ok || d.Name.Name != id.Name || receiverName(d) != receiverName(decl) {
			continue
		}
		found = true
		for _, e := range refactor.DeleteDecl(pgf.Tok, curDecl) {
			src = slices.Concat(src[:pgf.Tok.Offset(e.Pos)], src[pgf.Tok.Offset(e.End):])
		}
	}
	if !found {
		return nil, fmt.Errorf("the declaration of `%s` got lost", id.Name)
	}
	after[f.pgf.URI] = src
	var out []protocol.DocumentChange
	for uri, src := range moremaps.Sorted(after) {
		g, err := c.file(uri)
		if err != nil {
			return nil, err
		}
		change, err := c.change(uri, g, src)
		if err != nil {
			return nil, err
		}
		if change != nil {
			out = append(out, *change)
		}
	}
	return out, nil
}

// semadexReceiver is receiverName for a function that is not at hand as syntax.
func semadexReceiver(fn *types.Func) string {
	recv := fn.Signature().Recv()
	if recv == nil {
		return ""
	}
	t := types.Unalias(recv.Type())
	if p, ok := t.(*types.Pointer); ok {
		t = types.Unalias(p.Elem())
	}
	if named, ok := t.(*types.Named); ok {
		return named.Obj().Name()
	}
	return ""
}

func receiverName(d *ast.FuncDecl) string {
	if d.Recv.NumFields() == 0 {
		return ""
	}
	_, name, _ := astutil.UnpackRecv(d.Recv.List[0].Type)
	if name == nil {
		return ""
	}
	return name.Name
}

// -- extract an expression or a type --

// expression returns the expression or struct type that a range covers, if it is in a function
// or, for types, anywhere.
func (f *changeFile) expression(start, end token.Pos) (inspector.Cursor, ast.Expr, bool) {
	for start < end && strings.ContainsAny(f.source(start, start+1), " \t\r\n") {
		start++
	}
	for start < end && strings.ContainsAny(f.source(end-1, end), " \t\r\n") {
		end--
	}
	if start == end {
		return inspector.Cursor{}, nil, false
	}
	cur, ok := f.pgf.Cursor().FindByPos(start, end)
	if !ok || cur.Node().Pos() != start || cur.Node().End() != end {
		return inspector.Cursor{}, nil, false
	}
	e, ok := cur.Node().(ast.Expr)
	if !ok {
		return inspector.Cursor{}, nil, false
	}
	if is[*ast.StructType](e) {
		return cur, e, true
	}
	tv, ok := f.pkg.TypesInfo().Types[e]
	if !ok || !tv.IsValue() || tv.Type == nil || is[*types.Tuple](tv.Type) || is[*ast.KeyValueExpr](e) {
		return inspector.Cursor{}, nil, false
	}
	if tv.Value != nil || is[*ast.Ident](e) { // constants and plain names gain nothing
		return inspector.Cursor{}, nil, false
	}
	switch p := cur.Parent().Node().(type) {
	case *ast.AssignStmt: // the left side is no value
		if slices.Contains(p.Lhs, e) {
			return inspector.Cursor{}, nil, false
		}
	case *ast.UnaryExpr:
		if p.Op == token.AND {
			return inspector.Cursor{}, nil, false
		}
	case *ast.IncDecStmt, *ast.ExprStmt, *ast.GoStmt, *ast.DeferStmt:
		return inspector.Cursor{}, nil, false
	}
	for range cur.Enclosing((*ast.FuncDecl)(nil)) {
		return cur, e, true
	}
	return inspector.Cursor{}, nil, false
}

// topDecl returns the start of the declaration around a node, comments included, and its end.
func topDecl(cur inspector.Cursor) (start, end token.Pos) {
	for c := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.GenDecl)(nil)) {
		n := c.Node()
		start, end = n.Pos(), n.End()
		switch n := n.(type) {
		case *ast.FuncDecl:
			if n.Doc != nil {
				start = n.Doc.Pos()
			}
		case *ast.GenDecl:
			if n.Doc != nil {
				start = n.Doc.Pos()
			}
		}
	}
	return start, end
}

func (c *changeSet) extractExpression(f *changeFile, cur inspector.Cursor, e ast.Expr, name string) ([]protocol.DocumentChange, error) {
	info := f.pkg.TypesInfo()
	inside := func(o types.Object) bool { return e.Pos() <= o.Pos() && o.Pos() < e.End() }
	var params []*types.Var
	consts := ""
	for c := range cur.Preorder((*ast.Ident)(nil), (*ast.UnaryExpr)(nil)) {
		if u, ok := c.Node().(*ast.UnaryExpr); ok {
			if id, ok := ast.Unparen(u.X).(*ast.Ident); ok && u.Op == token.AND {
				if v, ok := info.Uses[id].(*types.Var); ok && !inside(v) && v.Parent() != f.pkg.Types().Scope() {
					return nil, fmt.Errorf("the expression takes the address of `%s`, which a function would copy", id.Name)
				}
			}
			continue
		}
		o := info.Uses[c.Node().(*ast.Ident)]
		if o == nil || o.Pkg() != f.pkg.Types() || o.Parent() == nil || o.Parent() == f.pkg.Types().Scope() || inside(o) || is[*types.PkgName](o) {
			continue
		}
		if o, ok := o.(*types.TypeName); ok && is[*types.TypeParam](o.Type()) {
			continue
		}
		if text := semadexConst(o); text != "" {
			if !strings.Contains(consts, text) {
				consts += text + "\n"
			}
			continue
		}
		switch o := o.(type) {
		case *types.Var:
			if c.ParentEdgeKind() == edge.AssignStmt_Lhs || c.ParentEdgeKind() == edge.IncDecStmt_X {
				return nil, fmt.Errorf("the expression changes `%s`", o.Name())
			}
			if !slices.Contains(params, o) {
				params = append(params, o)
			}
		default:
			return nil, fmt.Errorf("the expression needs `%s`, which is local", o.Name())
		}
	}
	q := f.qualifier(cur.Node().Pos())
	var list, args []string
	var given []*ast.Field
	for i, p := range params {
		if err := f.writable(p.Type(), true); err != nil {
			return nil, err
		}
		args = append(args, p.Name())
		given = append(given, &ast.Field{Type: typeAsCode(p.Type(), q)})
		t := types.TypeString(p.Type(), q)
		if i+1 < len(params) && types.Identical(params[i+1].Type(), p.Type()) {
			list = append(list, p.Name())
		} else {
			list = append(list, p.Name()+" "+t)
		}
	}
	result := types.Default(info.TypeOf(e))
	if result == types.Typ[types.UntypedNil] {
		return nil, fmt.Errorf("`nil` has no type")
	}
	if err := f.writable(result, true); err != nil {
		return nil, err
	}
	typeParams, typeArgs := "", ""
	if from, ok := enclosingDecl(cur).(*ast.FuncDecl); ok {
		var tparams *ast.FieldList
		back := []*ast.Field{{Type: typeAsCode(result, q)}}
		tparams, typeArgs = semadexTypeParams(info, q, from, false, given, back, &ast.BlockStmt{List: []ast.Stmt{&ast.ExprStmt{X: e}}})
		if tparams != nil {
			var all []string
			for _, f := range tparams.List {
				for _, n := range f.Names {
					all = append(all, n.Name+" "+f.Type.(*ast.Ident).Name)
				}
			}
			typeParams = "[" + strings.Join(all, ", ") + "]"
		}
	}
	_, end := topDecl(cur)
	f.replace(e.Pos(), e.End(), name+typeArgs+"("+strings.Join(args, ", ")+")")
	f.replace(end, end, fmt.Sprintf("\n\nfunc %s%s(%s) %s {\n%sreturn %s\n}\n", name, typeParams, strings.Join(list, ", "), types.TypeString(result, q), consts, f.source(e.Pos(), e.End())))
	return c.changes()
}

// writable reports an error if a type can't be written at package level in this file: it is local
// to a function, or another package keeps it to itself. Only generic code can have type parameters.
func (f *changeFile) writable(t types.Type, generic bool) error {
	var err error
	for o := range typeNames(t) {
		switch {
		case o.Parent() == types.Universe || o.Pkg() == nil:
		case is[*types.TypeParam](o.Type()):
			if !generic {
				err = fmt.Errorf("it needs the type parameter `%s`", o.Name())
			}
		case o.Pkg() == f.pkg.Types() && o.Parent() != f.pkg.Types().Scope():
			err = fmt.Errorf("it needs the type `%s`, which is local", o.Name())
		case o.Pkg() != f.pkg.Types() && !o.Exported():
			err = fmt.Errorf("it needs the type `%s.%s`, which is not exported", o.Pkg().Name(), o.Name())
		}
	}
	return err
}

// typeNames returns the names that writing a type takes.
func typeNames(t types.Type) map[*types.TypeName]bool {
	out := make(map[*types.TypeName]bool)
	var visit func(t types.Type)
	tuple := func(t *types.Tuple) {
		for v := range t.Variables() {
			visit(v.Type())
		}
	}
	visit = func(t types.Type) {
		switch t := t.(type) {
		case typesinternal.NamedOrAlias:
			out[t.Obj()] = true
			for a := range t.TypeArgs().Types() {
				visit(a)
			}
		case *types.TypeParam:
			out[t.Obj()] = true
		case *types.Map:
			visit(t.Key())
			visit(t.Elem())
		case *types.Signature:
			tuple(t.Params())
			tuple(t.Results())
		case *types.Struct:
			for v := range t.Fields() {
				visit(v.Type())
			}
		case *types.Interface:
			for m := range t.ExplicitMethods() {
				visit(m.Type())
			}
			for e := range t.EmbeddedTypes() {
				visit(e)
			}
		case *types.Union:
			for term := range t.Terms() {
				visit(term.Type())
			}
		case interface{ Elem() types.Type }:
			visit(t.Elem())
		}
	}
	visit(t)
	return out
}

func (c *changeSet) extractType(f *changeFile, cur inspector.Cursor, e ast.Expr, name string) ([]protocol.DocumentChange, error) {
	t := f.pkg.TypesInfo().TypeOf(e)
	if t == nil {
		return nil, fmt.Errorf("the type of this is not known")
	}
	if err := f.writable(t, false); err != nil {
		return nil, err
	}
	// []struct{...} and []Name are different types, struct{...} and Name convert by themselves.
	// So the same literal type elsewhere in the package is only a problem inside another type.
	switch cur.ParentEdgeKind() {
	case edge.ValueSpec_Type, edge.Field_Type, edge.CompositeLit_Type:
	default:
		for s := range f.pgf.Cursor().Preorder((*ast.StructType)(nil)) {
			o := s.Node().(*ast.StructType)
			if ot := f.pkg.TypesInfo().TypeOf(o); o != e && ot != nil && types.Identical(ot, t) {
				return nil, fmt.Errorf("the same type is written again at %s; types around it would no longer match", c.at(f, o.Pos()))
			}
		}
	}
	start, end := topDecl(cur)
	at, before, after := end, "\n\n", "\n"
	if start.IsValid() && is[*ast.GenDecl](enclosingDecl(cur)) {
		at, before, after = start, "", "\n\n"
	}
	f.replace(e.Pos(), e.End(), name)
	f.replace(at, at, before+"type "+name+" "+f.source(e.Pos(), e.End())+after)
	return c.changes()
}

func enclosingDecl(cur inspector.Cursor) (out ast.Node) {
	for c := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.GenDecl)(nil)) {
		out = c.Node()
	}
	return out
}

// -- extract interface --

var identifier = regexp.MustCompile(`^[\pL_][\pL\pN_]*$`)

func (c *changeSet) extractInterface(f *changeFile, cur inspector.Cursor, id *ast.Ident, param string) ([]protocol.DocumentChange, error) {
	name, list, chosen := strings.Cut(param, ":")
	name = strings.TrimSpace(name)
	if err := f.fresh(name); err != nil {
		return nil, err
	}
	spec := cur.Parent().Node().(*ast.TypeSpec)
	named := f.pkg.TypesInfo().Defs[id].Type().(*types.Named)
	params := ""
	if tparams := named.TypeParams(); tparams.Len() > 0 {
		// Methods name the type's parameters as they like; go back to the declaration's names.
		var args []types.Type
		for t := range tparams.TypeParams() {
			args = append(args, t)
		}
		inst, err := types.Instantiate(nil, named, args, false)
		if err != nil {
			return nil, err
		}
		named = inst.(*types.Named)
		params = f.source(spec.TypeParams.Pos(), spec.TypeParams.End())
	}
	methods := make(map[string]*types.Func)
	var names []string
	for m := range named.Methods() {
		methods[m.Name()] = m
		if m.Exported() {
			names = append(names, m.Name())
		}
	}
	if chosen {
		names = nil
		for m := range strings.SplitSeq(list, ",") {
			if m = strings.TrimSpace(m); methods[m] == nil {
				return nil, fmt.Errorf("`%s` has no method `%s`", id.Name, m)
			}
			names = append(names, m)
		}
	}
	if len(names) == 0 {
		return nil, fmt.Errorf("`%s` has no exported methods; name the ones you want, as in `%s: method`", id.Name, name)
	}
	var out strings.Builder
	fmt.Fprintf(&out, "// %s is implemented by [%s].\ntype %s%s interface {\n", name, id.Name, name, params)
	for _, m := range names {
		if methods[m].Signature().TypeParams().Len() > 0 {
			return nil, fmt.Errorf("the method `%s` has type parameters of its own", m)
		}
		sig := types.TypeString(methods[m].Signature(), f.qualifier(id.Pos()))
		out.WriteString("\t" + m + strings.TrimPrefix(sig, "func") + "\n")
	}
	out.WriteString("}\n\n")
	decl := cur.Parent().Parent().Node().(*ast.GenDecl)
	at := decl.Pos()
	if decl.Doc != nil {
		at = decl.Doc.Pos()
	}
	f.replace(at, at, out.String())
	return c.changes()
}

// fresh reports an error if a name can't be declared in the file's package.
func (f *changeFile) fresh(name string) error {
	if !identifier.MatchString(name) || token.IsKeyword(name) {
		return fmt.Errorf("`%s` is not a name", name)
	}
	if o := f.pkg.Types().Scope().Lookup(name); o != nil {
		return fmt.Errorf("`%s` exists already in this package", name)
	}
	if s := f.pkg.TypesInfo().Scopes[f.pgf.File]; s != nil && s.Lookup(name) != nil {
		return fmt.Errorf("`%s` is an import of this file", name)
	}
	return nil
}

// -- constructor --

func (c *changeSet) constructor(f *changeFile, cur inspector.Cursor, id *ast.Ident, param string) ([]protocol.DocumentChange, error) {
	name, list, chosen := strings.Cut(param, "(")
	name = strings.TrimSpace(name)
	if err := f.fresh(name); err != nil {
		return nil, err
	}
	spec := cur.Parent().Node().(*ast.TypeSpec)
	s, ok := spec.Type.(*ast.StructType)
	if !ok {
		return nil, fmt.Errorf("`%s` is not a struct", id.Name)
	}
	type field struct{ name, param, typ string }
	var all []field
	taken := make(map[string]bool)
	paramFor := func(name string) string {
		runes := []rune(name)
		n := 0 // ID -> id, URLPath -> urlPath
		for n < len(runes) && strings.ToUpper(string(runes[n])) == string(runes[n]) && strings.ToLower(string(runes[n])) != string(runes[n]) {
			n++
		}
		if n > 1 && n < len(runes) {
			n--
		}
		p := strings.ToLower(string(runes[:n])) + string(runes[n:])
		for token.IsKeyword(p) || taken[p] || scopeHas(f.pkg.TypesInfo().Scopes[f.pgf.File], p, token.NoPos) {
			p += "_"
		}
		taken[p] = true
		return p
	}
	for fid, fl := range astutil.Fields(s.Fields) {
		typ := f.source(fl.Type.Pos(), fl.Type.End())
		switch {
		case fid == nil:
			t := fl.Type
			if star, ok := t.(*ast.StarExpr); ok {
				t = star.X
			}
			switch x := t.(type) {
			case *ast.IndexExpr:
				t = x.X
			case *ast.IndexListExpr:
				t = x.X
			}
			switch t := t.(type) {
			case *ast.Ident:
				all = append(all, field{name: t.Name, typ: typ})
			case *ast.SelectorExpr:
				all = append(all, field{name: t.Sel.Name, typ: typ})
			}
		case fid.Name != "_":
			all = append(all, field{name: fid.Name, typ: typ})
		}
	}
	use := all
	if chosen {
		use = nil
		for want := range strings.SplitSeq(strings.TrimSuffix(strings.TrimSpace(list), ")"), ",") {
			if want = strings.TrimSpace(want); want == "" {
				continue
			}
			i := slices.IndexFunc(all, func(a field) bool { return a.name == want })
			if i < 0 {
				return nil, fmt.Errorf("`%s` has no field `%s`", id.Name, want)
			}
			use = append(use, all[i])
		}
	}
	tparams, targs := "", ""
	if spec.TypeParams != nil {
		tparams = f.source(spec.TypeParams.Pos(), spec.TypeParams.End())
		var names []string
		for p := range astutil.Fields(spec.TypeParams) {
			names = append(names, p.Name)
			taken[p.Name] = true
		}
		targs = "[" + strings.Join(names, ", ") + "]"
	}
	var params, values []string
	for i := range use {
		use[i].param = paramFor(use[i].name)
		if i+1 < len(use) && use[i+1].typ == use[i].typ {
			params = append(params, use[i].param)
		} else {
			params = append(params, use[i].param+" "+use[i].typ)
		}
		values = append(values, use[i].name+": "+use[i].param)
	}
	body := strings.Join(values, ", ")
	if len(values) > 3 {
		body = "\n" + strings.Join(values, ",\n") + ",\n"
	}
	decl := cur.Parent().Parent().Node().(*ast.GenDecl)
	f.replace(decl.End(), decl.End(), fmt.Sprintf("\n\n// %s returns a new [%s].\nfunc %s%s(%s) *%s%s {\nreturn &%s%s{%s}\n}\n",
		name, id.Name, name, tparams, strings.Join(params, ", "), id.Name, targs, id.Name, targs, body))
	return c.changes()
}

// wholeStatements reports whether a range cuts no statement in two. Gopls would extract the
// statements that are partly inside, and leave the rest behind.
//
// Neither can it extract constants and types that later code needs.
func wholeStatements(pgf *parsego.File, start, end token.Pos) bool {
	some := false
	declared := make(map[string]bool)
	for cur := range pgf.Cursor().Preorder((*ast.BlockStmt)(nil), (*ast.CaseClause)(nil), (*ast.CommClause)(nil)) {
		var list []ast.Stmt
		switch n := cur.Node().(type) {
		case *ast.BlockStmt:
			list = n.List
		case *ast.CaseClause:
			list = n.Body
		case *ast.CommClause:
			list = n.Body
		}
		for _, s := range list {
			outside := s.End() <= start || end <= s.Pos()
			inside := start <= s.Pos() && s.End() <= end
			around := s.Pos() <= start && end <= s.End()
			if !outside && !inside && !around {
				return false
			}
			some = some || inside
			if d, ok := s.(*ast.DeclStmt); ok && inside && d.Decl.(*ast.GenDecl).Tok != token.VAR {
				for _, spec := range d.Decl.(*ast.GenDecl).Specs {
					switch spec := spec.(type) {
					case *ast.TypeSpec:
						declared[spec.Name.Name] = true
					case *ast.ValueSpec:
						for _, n := range spec.Names {
							declared[n.Name] = true
						}
					}
				}
			}
		}
	}
	if cur, ok := pgf.Cursor().FindByPos(start, end); ok {
		for fn := range cur.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
			var ftype *ast.FuncType
			switch fn := fn.Node().(type) {
			case *ast.FuncDecl:
				ftype = fn.Type
			case *ast.FuncLit:
				ftype = fn.Type
			}
			for r := range fn.Preorder((*ast.ReturnStmt)(nil)) {
				// Gopls would write `return f(), true` for a return of all results of f.
				if r := r.Node().(*ast.ReturnStmt); start <= r.Pos() && r.End() < end && len(r.Results) == 1 && ftype.Results.NumFields() > 1 {
					return false
				}
			}
			break
		}
	}
	if len(declared) > 0 {
		cur, _ := pgf.Cursor().FindByPos(start, end)
		for fn := range cur.Enclosing((*ast.FuncDecl)(nil)) {
			for id := range fn.Preorder((*ast.Ident)(nil)) {
				if id := id.Node().(*ast.Ident); id.Pos() >= end && declared[id.Name] {
					return false
				}
			}
		}
	}
	return some
}

// -- names for gopls's own refactorings --

var placeholder = regexp.MustCompile(`\b(newFunction|newMethod|newVar|newConst)\d*\b`)

// SemadexPlaceholder is the name that a gopls refactoring of this kind invents, or "".
func SemadexPlaceholder(kind protocol.CodeActionKind) string {
	switch strings.TrimSuffix(string(kind), "-all") {
	case "refactor.extract.function":
		return "newFunction"
	case "refactor.extract.method":
		return "newMethod"
	case "refactor.extract.variable":
		return "newVar"
	case "refactor.extract.constant":
		return "newConst"
	}
	return ""
}

// SemadexNamed gives what an extraction makes the name that the user chose.
func SemadexNamed(ctx context.Context, snapshot *cache.Snapshot, edit *protocol.WorkspaceEdit, name string) error {
	if placeholder.FindString(name) == name {
		return nil
	}
	if !identifier.MatchString(name) || token.IsKeyword(name) {
		return fmt.Errorf("`%s` is not a name", name)
	}
	for _, ch := range edit.DocumentChanges {
		if ch.TextDocumentEdit == nil {
			continue
		}
		uri := ch.TextDocumentEdit.TextDocument.URI
		c := newChangeSet(ctx, snapshot)
		f, err := c.file(uri)
		if err != nil {
			return err
		}
		edits := protocol.AsTextEdits(ch.TextDocumentEdit.Edits)
		for i, e := range edits {
			if !placeholder.MatchString(e.NewText) {
				continue
			}
			start, end, err := f.pgf.RangePos(e.Range)
			if err != nil {
				return err
			}
			// The name must be free where it is used and where it is declared.
			if cur, ok := f.pgf.Cursor().FindByPos(start, end); ok {
				for fn := range cur.Enclosing((*ast.FuncDecl)(nil)) {
					for id := range fn.Preorder((*ast.Ident)(nil)) {
						if id := id.Node().(*ast.Ident); id.Name == name && id.Pos() != fn.Node().(*ast.FuncDecl).Name.Pos() && !is[*ast.SelectorExpr](id) {
							if o := f.pkg.TypesInfo().ObjectOf(id); o != nil && (o.Parent() != nil) {
								return fmt.Errorf("`%s` is already used at %s", name, c.at(f, id.Pos()))
							}
						}
					}
				}
			}
			if strings.Contains(e.NewText, "func newFunction") || strings.Contains(e.NewText, "const newConst") {
				if err := f.fresh(name); err != nil {
					return err
				}
			}
			edits[i].NewText = placeholder.ReplaceAllString(e.NewText, name)
		}
		ch.TextDocumentEdit.Edits = protocol.AsAnnotatedTextEdits(edits)
	}
	return nil
}

// SemadexIsNil reports whether a range covers just "nil".
func SemadexIsNil(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, rng protocol.Range) bool {
	pgf, err := snapshot.ParseGo(ctx, fh, parsego.Full)
	if err != nil {
		return false
	}
	start, end, err := pgf.RangePos(rng)
	if err != nil {
		return false
	}
	return strings.Trim(string(pgf.Src[pgf.Tok.Offset(start):pgf.Tok.Offset(end)]), " \t\n:,;") == "nil"
}

// semadexBound reports what binds statements to the function they are in, so that they would do
// something else in a function of their own: a deferred call would run at the end of that one, with a
// lock released too early, and recover only works in the deferred function itself.
func semadexBound(pgf *parsego.File, info *types.Info, first, last inspector.Cursor) error {
	var typ *ast.FuncType
	var body *ast.BlockStmt
	for c := range first.Enclosing((*ast.FuncDecl)(nil), (*ast.FuncLit)(nil)) {
		switch n := c.Node().(type) {
		case *ast.FuncDecl:
			typ, body = n.Type, n.Body
		case *ast.FuncLit:
			typ, body = n.Type, n.Body
		}
		break
	}
	if body == nil {
		return nil
	}
	// At the end of the function both end at the same time, but a deferred function could still
	// change a result that has a name.
	named := typ.Results != nil && len(typ.Results.List) > 0 && len(typ.Results.List[0].Names) > 0
	atEnd := first.Parent().Node() == body && last.Node() == body.List[len(body.List)-1] && !named
	var err error
	for _, s := range body.List {
		ast.Inspect(s, func(n ast.Node) bool {
			if n == nil || err != nil || n.End() <= first.Node().Pos() || last.Node().End() <= n.Pos() {
				return false
			}
			switch n := n.(type) {
			case *ast.FuncLit:
				return false
			case *ast.DeferStmt:
				if n.Pos() >= first.Node().Pos() && !atEnd {
					err = fmt.Errorf("`defer` at line %d would run at the end of the new function, not of this one; select up to the end of the function, or leave it out", pgf.Tok.Line(n.Pos()))
				}
			case *ast.CallExpr:
				if id, ok := n.Fun.(*ast.Ident); ok && info.Uses[id] == types.Universe.Lookup("recover") && n.Pos() >= first.Node().Pos() {
					err = fmt.Errorf("`recover` at line %d would do nothing in another function than the deferred one", pgf.Tok.Line(n.Pos()))
				}
			}
			return true
		})
	}
	return err
}
