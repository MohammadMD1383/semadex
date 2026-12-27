// Part of semadex, not of gopls. See engines/go/README.md.

package server

import (
	"bytes"
	"context"
	"go/parser"
	"go/scanner"
	"go/token"
	"slices"
	"strings"

	"golang.org/x/tools/gopls/internal/cache"
	"golang.org/x/tools/gopls/internal/file"
	"golang.org/x/tools/gopls/internal/protocol"
)

// finishedLine returns a snapshot in which the line that ends at a position is complete, if its end is
// missing: `if len(n.` would take the next lines for its own, and hide functions below.
func finishedLine(ctx context.Context, snapshot *cache.Snapshot, fh file.Handle, pos protocol.Position) (*cache.Snapshot, file.Handle, func(), error) {
	same := func() {}
	src, err := fh.Content()
	if err != nil {
		return nil, nil, same, err
	}
	at, err := protocol.NewMapper(fh.URI(), src).PositionOffset(pos)
	if err != nil {
		return nil, nil, same, err
	}
	better := finishLine(src, at)
	if better == nil {
		return snapshot, fh, same, nil
	}
	preview, release := snapshot.SemadexPreview(ctx, map[protocol.DocumentURI][]byte{fh.URI(): better})
	other, err := preview.ReadFile(ctx, fh.URI())
	if err != nil {
		release()
		return nil, nil, same, err
	}
	return preview, other, release, nil
}

// finishLine returns the code with an end for the line that stops at an offset, or nil if it needs none.
func finishLine(src []byte, at int) []byte {
	rest, _, _ := bytes.Cut(src[at:], []byte("\n"))
	if len(bytes.TrimSpace(rest)) > 0 {
		return nil
	}
	line := src[bytes.LastIndexByte(src[:at], '\n')+1 : at]
	var sc scanner.Scanner
	failed := false
	sc.Init(token.NewFileSet().AddFile("", -1, len(line)), line, func(token.Position, string) { failed = true }, scanner.ScanComments)
	var open []token.Token
	first, last := token.ILLEGAL, token.ILLEGAL
	for {
		_, tok, lit := sc.Scan()
		if tok == token.EOF {
			break
		}
		if tok == token.SEMICOLON && lit == "\n" {
			continue
		}
		if first == token.ILLEGAL {
			first = tok
		}
		last = tok
		switch tok {
		case token.COMMENT:
			return nil
		case token.LPAREN, token.LBRACK, token.LBRACE:
			open = append(open, tok)
		case token.RPAREN, token.RBRACK, token.RBRACE:
			if len(open) > 0 {
				open = open[:len(open)-1]
			}
		}
	}
	if failed || last == token.ILLEGAL || last == token.LBRACE {
		return nil
	}
	name := "_"
	if last == token.IDENT {
		name = ""
	}
	end, all, braces := "", "", false
	for _, t := range slices.Backward(open) {
		braces = braces || t == token.LBRACE // what is in them can have more lines
		all += map[token.Token]string{token.LPAREN: ")", token.LBRACK: "]", token.LBRACE: "}"}[t]
		if !braces {
			end = all
		}
	}
	var best []byte
	least := syntaxMistakes(src)
	if last == token.PERIOD {
		least++ // the next line may only look like the end of this one
	}
	for _, end := range []string{end, all, end + " {", end + ",", ","} {
		if name+end == "" || strings.HasSuffix(end, "{") && first != token.IF && first != token.FOR && first != token.SWITCH && first != token.RBRACE {
			continue
		}
		code := string(src[:at]) + name + end + string(src[at:])
		if n := syntaxMistakes([]byte(code)); n < least {
			best, least = []byte(code), n
		}
	}
	return best
}

func syntaxMistakes(src []byte) int {
	_, err := parser.ParseFile(token.NewFileSet(), "", src, parser.SkipObjectResolution|parser.AllErrors)
	if list, ok := err.(scanner.ErrorList); ok {
		return len(list)
	}
	return 0
}
