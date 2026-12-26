// Part of semadex, not of gopls. See engines/go/README.md.

package golang

import (
	"fmt"
	"testing"
)

func TestCDeclarations(t *testing.T) {
	const text = `# 1 "a.h" 1
typedef struct node { struct node *next; int value, other[3]; } node_t;
typedef struct { int value; } plain;
typedef int (*callback)(int value);
enum color { RED, GREEN = 2, /* BLUE */ };
extern "C" {
extern int puts(const char *s) __attribute__((nothrow));
}
#define LIMIT 10
#define MAX(a, b) \
	((a) > (b) ? (a) : (b))
static int twice(int n) { int RED = add(n); return RED; }
int table[] = { LIMIT };
# 7 "b.h" 2
struct node; int last;
`
	for name, want := range map[string]string{
		"node":     "[{struct  a.h 1 false} {struct  b.h 7 false}]",
		"node_t":   "[{typedef  a.h 1 false}]",
		"value":    "[{field node a.h 1 false} {field plain a.h 2 false}]",
		"other":    "[{field node a.h 1 false}]",
		"callback": "[{typedef  a.h 3 false}]",
		"RED":      "[{enumerator  a.h 4 false}]",
		"BLUE":     "[]",
		"puts":     "[{function  a.h 6 false}]",
		"LIMIT":    "[{macro  a.h 8 false}]",
		"MAX":      "[{macro  a.h 9 false}]",
		"twice":    "[{function  a.h 11 true}]",
		"add":      "[]",
		"table":    "[{variable  a.h 12 false}]",
		"last":     "[{variable  b.h 7 false}]",
	} {
		if got := fmt.Sprint(cDeclarations(text, "", name)); got != want {
			t.Errorf("%s: got %s, want %s", name, got, want)
		}
	}
}
