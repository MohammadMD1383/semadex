# The Go engine

[gopls](https://go.dev/gopls) 0.25.0, the Go team's language server, with what an agent needs added
at build time. No copy of gopls is kept here:

- `build.sh` downloads the pinned version through the Go module proxy, which checks it against Go's
  public checksum database, applies the two below and builds the program.
- `gopls.patch` holds the changes to existing files. It is short on purpose.
- `new/` holds new files, in the folders of gopls they belong to. All but the tests and the analyzer
  are named `semadex_*.go`.

## What is added

| File | What for |
| --- | --- |
| `server/semadex_diagnostics.go` | A check of the whole project in one request. Errors that only follow from a syntax error or a build tag are left out, and so is advice on generated files. Memory goes back to the system when idle. |
| `server/semadex_refactor.go` | Every action ends in an edit that can be shown first. gopls has some that open a browser or ask in a dialog. |
| `golang/semadex_signature.go` | Change signature: parameters and results, in interfaces and all implementations, calls and returns |
| `golang/semadex_refactor.go` | Safe delete, inline everywhere, extract interface, type or expression, constructor, implement interface, struct tags, move |
| `golang/semadex_statements.go` | Handle an ignored error, surround with, unwrap |
| `golang/semadex_edit.go` | Edits across files, with imports added and dropped |
| `golang/semadex_move.go`, `server/semadex_move.go` | `workspace/willRenameFiles`: what else changes when a file or folder moves. Imports, package names, qualifiers and relative paths in `go.mod` and `go.work`, also in files for other systems. A move that would not compile is refused with the reason. |
| `golang/semadex_modules.go` | What a move from one module to another needs in `go.mod` and `go.sum` |
| `golang/semadex_asm.go` | Renames and moves in what names Go declarations from outside of Go code: assembly for every processor, and `//go:linkname` directives. Where each processor has its own declaration, only the assembly that is built with the renamed one changes |
| `cache/semadex_preview.go` | The project as it would be after an edit. Every refactoring is compiled this way first, and refused if it would break something. |
| `cache/semadex_builds.go`, `server/semadex_builds.go`, `golang/semadex_builds.go` | The project for other systems and build tags, found from the files that are left out, and loaded only when one of them mentions the name in question |
| `golang/semadex_graph.go`, `server/semadex_tasks.go` | What uses what in the whole project, for `run unused` and `run affected-tests`. In doubt it takes something as used. |
| `server/semadex_tests.go`, `server/semadex_coverage.go` | `run tests` and `run coverage`, by way of `go test` |
| `server/semadex_api.go`, `golang/semadex_library_uses.go` | `run api-diff`, with golang.org/x/exp/apidiff |
| `golang/semadex_extract.go` | An extracted function doesn't give back what is the same in every return with an error, gets the type parameters it needs, and declares constants without a type again |
| `golang/semadex_shape.go`, `server/semadex_shape.go` | `run find` and `run replace`: patterns are Go code with placeholders, compared with syntax trees and types. The result of a replacement is compiled before it is shown. |
| `golang/semadex_dependencies.go`, `server/semadex_dependencies.go` | `run dependencies` |
| `golang/semadex_template.go`, `server/semadex_template.go` | Templates. It follows `*template.Template` values through the program to learn which files make up a set and what type of data each gets. What it can't follow gives no error. |
| `cache/semadex_c.go`, `golang/semadex_c.go`, `server/semadex_c.go` | C code used through cgo: definitions by way of the C preprocessor, and the C compiler's errors. Large C sources are left out when a project is loaded, which otherwise compiles them all. For those the compiler only looks for errors, and what it said is remembered until a file changes. |
| `golang/semadex_c_rename.go` | Renames and uses of C names, word by word in C code and through the types that cgo writes in Go |
| `golang/semadex_convert.go` | Function to method and back, parameters into a struct, a value to a parameter, getter and setter |
| `golang/semadex_fixes.go` | More quick fixes for compile errors |
| `golang/semadex_names.go` | Whether a name fits the place of a misspelled one |
| `golang/semadex_examples.go` | Renames testable examples along with what they show |
| `golang/semadex_infer.go` | Writes out type arguments that Go infers, which gopls's inliner needs |
| `golang/semadex_outside.go` | Says what leaves a file out of every build |
| `server/semadex_memory.go` | The memory limit, from what the machine or container has and the project needs |
| `golang/semadex_addtest.go` | A test for a function: picks types for type parameters, and the file |
| `golang/semadex_logic.go` | A yes or no turned around, if to switch and back, one if and two |
| `analysis/sqlargs` | Counts the placeholders and columns of SQL against the Go values |
| `golang/semadex_builtin.go` | Lets `doc` and others name what the language has built in |
| `server/semadex_profile.go` | `run profile`: builds with an extra file that writes the profiles, and reads them |
| `server/semadex_modfile.go` | Outline and definitions in `go.mod` and `go.work` |
| `server/semadex_bazel.go`, `cache/semadex_bazel.go` | Finds projects that only Bazel can list, and asks rules_go's driver for programs too, which `./...` leaves out |
| `analysis/unclosed` | Finds what is opened and not closed on every path |
| `analysis/failed` | Finds uses of results that are nil because the call failed. It knows of other functions only what they return with an error and which arguments they can't do without |
| `analysis/testsignature` | Finds tests with parameters or results that `go test` refuses, which compile all the same |
| `server/semadex_completion.go` | Completion where the rest of a line is not written yet: the next lines are no part of it |
| `golang/semadex_flow.go` | What changes where: whether a new function would lose a change, and whether an expression or an argument has the same value in its new place |
| `golang/semadex_inline.go` | Inlining a variable takes the variable away with its only use, and refuses where that changes what happens |
| `cache/semadex_index.go` | Deletes old lists of the module cache, which gopls leaves behind with every new library |
| `cache/semadex_library.go` | Library sources are read again instead of kept in memory |

The patch hooks these in, handles changes on disk before the next request is answered, limits gopls's caches, and names methods `Type.Method` in outlines and
search results. It also mends a gap in gopls: references, implementations and renames missed the
packages that had to be loaded again because an import had just changed. Quick fixes are found again
for clients that ask for diagnostics instead of waiting for them.

## Changing it

```sh
engines/go/build.sh /tmp/semadex-go        # sources are then in engines/go/target/gopls
cd engines/go/target/gopls && go test ./internal/test/semadex
```

Edit there with git (`git init && git add -A && git commit` right after a build of the unchanged
sources), then write the diff of existing files to `gopls.patch` and copy new files to `new/`.

A new gopls version: change `version` in `build.sh`, and mend the patch where it no longer applies.

## The debugger

`debug/` is a second program around [Delve](https://github.com/go-delve/delve), used as a library. It
takes the command a person would type, builds it without optimizations, and speaks the Debug Adapter
Protocol on stdin and stdout. Compared with `dlv dap` it shows values a few levels deep, calls
functions and assigns without a special word, after a panic starts the stack where it happened, and
finds the sources of programs built with `-trimpath`. A program it attached to runs on afterwards.

## Nil checks

`nil/` runs [NilAway](https://github.com/uber-go/nilaway) as a tool of `go vet`, so go remembers what
it checked. It leaves out what only tests do and slices, which may be nil, and puts each finding in
one line. `guard.go` drops findings that NilAway reports because it doesn't see the guard, or that are
guesses: variables that something assigns, results that are only nil together with another,
implementations that do nothing, elements of maps, globals that a program sets when it starts. In ten
known projects that leaves about 30 of 145. What is left is still possible and not certain, so only
`analysis/failed` is part of `check`.
