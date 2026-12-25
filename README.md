# semadex

An IDE for AI agents: compiler-grade code intelligence over a CLI and MCP, light enough for a
2-core machine with 4 GB of memory.

> Early. Java and Kotlin work, with the gaps listed below. JavaScript/TypeScript and PHP are next,
> then Go and Rust.

```console
$ semadex refs 'StringUtils#isBlank'
$ semadex doc parseAnnotationWhere
$ semadex complete src/User.java:40:1 --expr 'user.getName().'
$ semadex check --changed
$ semadex rename 'User#key' keyName --apply
$ semadex verify
```

- **No guessing.** An ambiguous name exits with 2 and lists the candidates, ready to paste.
- **Short answers.** Text by default, `--json` and `--yaml` on every command, lists cut at 50.
- **Edits are shown first.** Changes print a diff; `--apply` writes them all or none.
- **Always current.** Edit files with any tool; the next query sees the change.

`semadex --help` lists every command. A place is `file:line:name`, `file:line:column`, or a symbol:
`Type`, `Type#member`, `pkg.Type`, `file#name`.

## Build

```sh
cargo build --release
scripts/build-engines.sh     # the Java and Kotlin engines, several minutes
```

## MCP

```json
{"mcpServers": {"semadex": {"command": "/path/to/semadex", "args": ["mcp"]}}}
```

## Exit codes

| | |
|---|---|
| 0 | ok |
| 1 | nothing found, `check` found errors, or a task failed |
| 2 | ambiguous, candidates on stderr |
| 3 | wrong usage |
| 4 | no plugin for this file, or the engine can't do this |
| 5 | file error |
| 6 | internal error |

## How it works

The first query in a project starts a background process that keeps the language engines warm;
later ones take milliseconds. Engines stop after 5 idle minutes and the process after 15.
Languages are plugins: a manifest and a native engine that speaks LSP. See
[docs/plugins.md](docs/plugins.md).

## Known gaps in Java and Kotlin

- Java code that uses Kotlin classes of the same project gets false errors.
- Kotlin's `check` misses many wrong argument and initializer types; `verify` finds them.
- Gradle source sets other than `main` and `test` are checked as if they were one module.
- Formatting Kotlin needs the `ktrs` program on the path.

## Licence

Apache-2.0. The engines are forks of other projects, listed in
[engines/UPSTREAM.md](engines/UPSTREAM.md).
