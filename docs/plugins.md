# Writing a language plugin

A plugin is a folder with a `plugin.toml` and the programs it names. The core does everything
that is the same for all languages: finding the project, starting and stopping engines, watching
files, resolving names, applying edits, running tasks, and the CLI and MCP server.

**An engine is a native program that speaks the Language Server Protocol on stdin and stdout.**
LSP is the interface because most good engines already speak it, and what it lacks is small
(below). [`toy_engine.rs`](../crates/semadex/examples/toy_engine.rs) is a complete engine in
150 lines, and [`plugins/jvm/plugin.toml`](../plugins/jvm/plugin.toml) a real manifest.

**Start with [`examples/plugin-cpp`](../examples/plugin-cpp)**: C and C++ with clangd, an existing language server without
any change, with tests and a release workflow. It is a sample, not the official C++ support, and is also published from
[a repository of its own](https://github.com/MohammadMD1383/semadex-plugin-cpp-sample). Copy it and put your language server in.

## Where plugins are found

First match for an `id` wins:

1. folders in `SEMADEX_PLUGIN_PATH`
2. `$XDG_DATA_HOME/semadex/plugins`, by default `~/.local/share/semadex/plugins` (`%LOCALAPPDATA%\semadex\plugins` on Windows)
3. `plugins` next to the program, or up to three folders above it

`semadex plugin list` shows what was found and what could not be read. `semadex plugin install`
puts plugins into the second of these. It takes

- `owner/repository`, or `owner/repository@v1.2.0`: the latest or that release on GitHub, see below
- a folder, a `.tar.gz` or `.zip` with the plugin's folder or its content, or the address of one
- the id of one of semadex's own, from the release of this semadex

`SEMADEX_PLUGINS_URL` names another place with the files of that release, and `SEMADEX_GITHUB_URL` another
GitHub: for a company's own, a mirror, or a machine without internet (`file:///...`).

## Publishing a plugin

Any public repository on GitHub will do. Its releases need these files, and nobody has to ask semadex:

- `semadex-plugin-<id>-<arch>-<os>.tar.gz` (or `.zip`, preferred on Windows) for each system, such as `semadex-plugin-cpp-x86_64-linux.tar.gz` or `semadex-plugin-cpp-x86_64-windows.zip`.
  `<arch>` is `x86_64` or `aarch64`, `<os>` is `linux`, `macos`, or `windows`.
- Or `semadex-plugin-<id>-any.tar.gz` (or `.zip`), when the plugin only names programs that are installed already
  or that run everywhere. An archive for the system goes before this one.
- `SHA256SUMS`, as `sha256sum *.tar.gz *.zip` writes it. Without it semadex installs the plugin and says that the
  download was not checked. It finds broken downloads; it doesn't show who made them.

An archive holds the plugin's folder or its content. The latest release is the one that GitHub calls so, and not
a pre-release. A plugin whose `id` is already taken by one from elsewhere, or by one of semadex's own, is
installed only with `--replace`.

### Getting listed

[`community-plugins.toml`](../community-plugins.toml) is the list of plugins by others. It comes with semadex,
which names a plugin from it for a file that nothing installed handles. It says that the plugin is from
outside, and never installs one by itself. Add yours with a pull request. A plugin in the list

- is in a public repository with an open source licence, and has a release that `semadex plugin install owner/repository` installs,
  with `SHA256SUMS`
- has an `id` and files that no plugin of semadex has
- answers `outline`, `def`, `refs` and `check` in a small project that is in its repository, tested there
- says in its README what has to be installed first, and whether anything leaves the machine

The plugin leaves the list when it stops working and nobody repairs it.

`semadex status` also shows running engines.

## plugin.toml

```toml
schema = 1              # this document
id = "go"
name = "Go"
version = "0.1.0"
notes = ["`check` covers all build tags."]    # optional: what an agent should know, see Skill

[[engine]]              # any number
id = "go"
command = ["{plugin}/bin/gopls"]          # {plugin} is this folder
languages = { go = "go" }                 # file extension, or a whole name such as "Cargo.toml" = LSP language id
roots = ["go.work", "go.mod"]             # the outermost folder with one of these is the root

# Optional:
watch = ["go.sum", "*.tmpl"]              # further files the engine must hear about
packages = true                           # optional: files say `package a.b` and lie in a/b; `rename` moves those folders
exclude = ['/testdata/']                  # regex on /path/in/project: not source, left out of --all
whole = ["go.work", "Cargo.toml: [workspace]"]  # optional: a file, or a file with a text, that says that projects below are parts of this one. Tasks asked for in a part are those of the whole
together = true                           # optional: one engine for all roots of a project, started in the innermost folder with all of them. Without it each root has its own, and `refs`, `rename`, `impl`, `callers` and `subs` also ask those of the projects that depend on the symbol's
generated = ["build/generated"]            # folders beside each file of `roots` where builds write source: the engine hears of it although git ignores it
restart = ["build/compile_commands.json"]  # paths below the root that the engine reads only when it starts: a change starts a new one
open-first = true                         # the engine reads the project only when a file is opened, so open one first
open-changed = true                       # the engine hears of changes only in open files, so open what changed; after many, or when a file is gone, a new one starts
shared = ["html"]                         # extensions in `languages` that count only below one of `roots`
checks = ["c", "h"]                       # other files below a root in which `check` finds errors, and nothing more
check = "complete"                        # default "certain", see Diagnostics
load-timeout = 300                        # seconds
ignore-progress = ["some-token"]          # progress that doesn't mean "busy"
background-progress = ["other-token"]     # still loading, but questions are answered or wait inside of the engine
initialization-options = { staticcheck = true }
env = { GOFLAGS = "-mod=readonly" }
stubs = { from = "other-engine", request = "x/stubs", files = ["ext"] }   # see Stubs

[[task]]                # any number
name = "test"                             # build, test, lint, format, verify, or your own
when = "go.mod"                           # only if this file is in the project root; "*.php" is any with that ending,
                                          # and ["go.mod", "go.work"] one of several
command = ["go", "test", "./..."]
problems = ['^\s*(?P<file>\S+\.go):(?P<line>\d+): (?P<message>.+)$']
details = 3                               # optional: lines after a problem that belong to it
counts = ['(?P<passed>\d+) passed']       # optional: how many tests ran
show = true                               # optional: print the output when nothing failed, too

[[task]]                # one task for each key of the object `scripts` in a JSON file
name = "{script}"
scripts = "package.json"                  # "deno.json#tasks" where the object has another name
command = ["npm", "run", "{script}"]

[[task]]                # a task the engine does itself: a question no other command asks
name = "api-diff"
engine = "go"                             # the id of an engine of this plugin, in place of `command`
about = "OLD NEW: what changed between two versions of a library"   # shown in the list of tasks
early = true                              # optional: the engine can do it while it still loads the project
anywhere = true                           # optional: it needs no project, such as a question about a library
core = "dependencies"                     # optional: semadex answers in place of the engine; also "unused",
                                          # "affected-tests", "coverage", "profile", "generate", "packages", "why", "outdated",
                                          # "audit", "find" and "replace". They know Java and Kotlin only
```

Unknown keys are errors. Of several tasks with one name, the first whose `when` matches wins, so
one plugin can serve several build tools. When plugins share a task's name, a task whose engine has a project
here goes first, and `semadex run rust:unused` names the plugin. Without `anywhere` a task of an engine is refused where
the project has no file of its language. `semadex run some/folder:test` looks for `when` and
`scripts` in that folder, for `when` in the root as well, and runs the task there. Other tasks run
in the project root. All have the caller's
environment, so they find the project's own tools. `problems` are regular expressions with the
groups `file`, `line`, `col`, `severity`, `code` and `message`, matched line by line, so give tools a
one-line output format such as PHPStan's `--error-format=raw`. Where the reason stands in the lines
below, as with failed assertions, `details` adds up to that many of them, ending at an empty line or
the next problem. `counts` are regular expressions with some of the groups `passed`, `failed`, `skipped` and `total`; their
numbers are added up over all lines, a group that is no number counts as one, and the first one that fits a line wins. Nobody
then takes a filter that fits no test for a success. `counted` names what is counted if that is not tests, such as `packages`
for `go test`. `verify` should run the most reliable
check the language has, the real compiler if there is one, without producing artefacts.

An engine's own task arrives as the request `semadex/task` with `{task, args, cwd}`: the name, the
words after it, and the caller's folder. The answer is `{ok, text, data}`: whether it succeeded, the
text to print, and the same as JSON for `--json`. An error is shown as wrong usage. A task that changes
files can leave the writing to semadex: with `edit`, a `WorkspaceEdit`, all files are written or none, and
new errors and warnings in them are added to the answer.

## Skill

semadex writes a skill for agents, with one file per plugin that comes from this manifest: the files it is for,
`check`, the tasks with their `about`, the programs it debugs, and `notes`. So a new task needs only an `about`.
`notes` are for what an agent would otherwise get wrong, one or two sentences each: what has to be installed, what is
slow the first time, what a refactoring takes as `--name`. Commands in it, written as `` `semadex …` ``, are run
through the command line parser by the tests, so one that no longer exists fails there. The file changes when the
plugin's `version` or its text does.

## Debuggers

A plugin brings a debugger by naming a program that speaks the
[Debug Adapter Protocol](https://microsoft.github.io/debug-adapter-protocol/) on stdin and stdout:

```toml
[[debugger]]
id = "go"
command = ["{plugin}/bin/dlv", "dap"]
programs = ["go", "dlv"]                  # first words of commands it can debug
files = ["go"]                            # or: extensions of the files with breakpoints; tried first
launch = { mode = "exec", program = "{program}", args = "{args}", cwd = "{cwd}", env = "{env}" }
attach = { mode = "local", processId = "{pid}" }   # optional: programs that run already
```

`launch` holds the arguments of the `launch` request. In it `{command}` is the command to debug as a
list, `{args}` the same without the first word, `{env}` an object with its environment, `{program}`
the first word, and `{cwd}` the folder. The adapter starts the program and ends it, with everything
it started, on `disconnect` and when its stdin closes. If it has to build the program first, it sends
`progressStart` and `progressEnd` around that, and the core waits longer for `initialized`.

`attach` holds the arguments of the `attach` request in the same way, with `{pid}`, a number, and
`{cwd}`. When such a session ends, `disconnect` says `terminateDebuggee: false`, and the adapter
takes its breakpoints out and lets the program go on. The same when its stdin closes.

The core sends `initialize`, `launch` or `attach`, `setBreakpoints` for each file after the event `initialized`,
`setExceptionBreakpoints` with the filters that are on by default or named `uncaught`,
`configurationDone`, and then `continue`, `next`, `stepIn`, `stepOut`, `pause`, `threads`,
`stackTrace`, `scopes`, `variables` and `evaluate` as the user asks. It relies on these:

- The first scope holds the local variables. Later ones marked `expensive` are shown only on request.
- `value` is the whole value on a few levels, such as `Cart { items: [ { price: 2 } ] }`. An agent
  can't click to open it. `variablesReference` is followed only after `evaluate`, one level deep.
- What a breakpoint with a `logMessage` prints is an `output` event with category `console`, and
  the `source` and `line` of the breakpoint.
- `breakpoint` events say when a breakpoint finds its code later, and `stopped` has
  `hitBreakpointIds`. Otherwise the report at the end calls it not reached.

Two additions of semadex, both optional. An adapter that answers `initialize` with
`"semadexEvaluatesWhileRunning": true` gets `evaluate` without a `frameId` while the program runs; if that
makes the program stop, it answers at once with an empty result. And the event `semadex/waiting` says that
the program will do nothing until its user does, like a page that has loaded, so that nobody waits for a stop.

`crates/semadex/examples/toy_debugger.rs` does it in 100 lines.

## What the core promises an engine

- **Positions are UTF-16.** The core converts to and from the characters people see.
- **The disk is the truth.** Before every query the core compares files with what the engine was
  last told, and sends one `workspace/didChangeWatchedFiles` with everything created, changed and
  deleted. An engine does not need to watch files itself.
- **Documents have versions.** A file is opened before the first question about it and gets a full
  text `didChange` when it changed. `complete --expr` shows the engine text that is not on disk,
  under a new version, and takes it back before any other query runs.
- **Readiness is `$/progress`.** While a token has begun and not ended, or for 150 ms after the
  last report or after `initialized`, the engine counts as loading and queries wait, up to
  `load-timeout`. An engine that loads in the background has to report it.
- **Engines get stopped.** After five idle minutes an engine receives `shutdown` and `exit`; the
  next query starts a new one. Cache on disk what is slow to compute.
- **Late answers are fine.** `ContentModified` (-32801), `ServerCancelled` (-32802) and
  `RequestCancelled` (-32800) are asked again, up to five times. After 60 seconds the core sends
  `$/cancelRequest` and gives up. Diagnostics may take as long as `load-timeout`.
- **Edits are all or nothing.** A `WorkspaceEdit` may edit, create, rename and delete files. The
  core shows it as a diff, checks that no file changed meanwhile and that all are inside the
  project, writes everything, and rolls back if one write fails. `workspace/applyEdit` is refused:
  return the edit instead.

## What the core asks for

An operation works when the engine announces its capability, else semadex exits with 4.

| Operation | LSP method |
|---|---|
| `outline`, `body` | `textDocument/documentSymbol` |
| `search`, and every symbol name | `workspace/symbol` |
| `def`, `typedef`, `impl` | `textDocument/definition`, `typeDefinition`, `implementation`. A definition that leads to its declaration, and back, is its own answer |
| `refs` | `textDocument/references` |
| `doc`, `signature` | `textDocument/hover`, `signatureHelp` |
| `complete` | `textDocument/completion` |
| `callers`, `callees` | `callHierarchy/*` |
| `supers`, `subs` | `typeHierarchy/*` |
| `check` | `textDocument/diagnostic`, else `publishDiagnostics` after `didOpen`; from 20 files on `workspace/diagnostic`, where announced |
| `fixes` | `textDocument/codeAction`, `codeAction/resolve` |
| `rename` | `textDocument/prepareRename`, `rename` |
| `rename OLD_PATH NEW_PATH` | `workspace/willRenameFiles`, if the engine offers `workspace.fileOperations.willRename`. The core moves the path itself, after the edits. The answer can move more files and folders with `rename` operations. With stubs (see Stubs) both engines are asked, A also about the stubs of the files that move, and each one's edits count only in its own files |
| `format` | `textDocument/formatting`. With `experimental.formatsWhileLoading` announced, also before the project is loaded. An error with the code -32803 or -32602 means that this file can't be formatted; the others still are |
| `imports` | `codeAction` with `only: ["source.organizeImports"]` |
| `expand` | `semadex/expandMacro`, where `experimental.expandMacro` is announced: takes a position, returns `{name, expansion}` or null |

A symbol of kind 101 is a type alias (`type`), which LSP has no number for.

## Names

Agents name symbols instead of counting columns. The core turns a name into a position:

- `Type`, `Type#member`, `pkg.Type`, `Type#method(int, String)` go through `workspace/symbol`. The
  engine's `name` and `containerName` decide, compared from the innermost part outwards. `.`, `#`, `\` and `::` separate parts. `name` may be the
  whole name (`App\User::find`); a container that it repeats is ignored. A symbol without a real
  position is looked up in its file's outline.
- `a::b::Name` that no container matches is tried once more with modules left out, because Rust and others
  export names from elsewhere: `tokio::sync::Mutex` is declared in `tokio::sync::mutex`.
- Libraries work the same way. Listing them must be cheap, so give a library symbol a `location` with
  only a `uri` and announce `workspaceSymbolProvider.resolveProvider`: the core asks
  `workspaceSymbol/resolve` for the few it needs, and the engine unpacks or decompiles then. A member
  that its type doesn't declare is looked up in the supertypes, through `typeHierarchy/*`.
- A library declaration whose code the engine can't show has `/* compiled code */` for a body. `body`
  then asks the other engines, which is how a Kotlin class gets its code from the Java decompiler.
- A symbol that can be reached under other paths, too, can list their containers in `data.alsoIn`.
- A document symbol that holds members of a type declared elsewhere, such as Rust's `impl Cart`, names
  the type in `extends`.
- `path/to/file#name` or `path/to/file#Outer.name` goes through that file's `documentSymbol`, so
  languages without qualified names need nothing extra.

Put parameters into `name` or `detail` of a document symbol, as in `(id: Int): User`. The core
shows them when a name is ambiguous, and uses them to pick an overload.

## Fixes and refactorings

`fixes` sends the range the agent gave, which can be whole lines, and shows every action by its
title. These help an agent:

- An action that can't be done here should be there with `disabled.reason`. The core shows the reason.
- An action that makes something new puts its name in `data.newName` and leaves out `edit`. The core
  replaces the name (or path, for a move) when the agent chose one, and sends the action to `codeAction/resolve`.
- `data.newName` can hold more than a name when the title says so: the JavaScript engine takes a path
  for "Move to another file", and for "Change signature" the new parameters, as in
  `b, a, c: string = "x"`, where the value of a new parameter is what callers pass.
- With `experimental.newErrors` announced, the core sends `semadex/newErrors` with a `textDocument` after it
  wrote a fix, and shows what comes back in `{items: [{uri, items: [diagnostic]}]}`: the errors that were not
  there before. Return null when that is not known. It is for refactorings that can break code.
- After `textDocument/rename`, and for a name that the agent chose, the core looks whether the name is taken: it shows
  the engine the changed files with `textDocument/didChange`, writes nothing, and asks for `textDocument/definition` at
  each place with that name. If one leads elsewhere than before, the change is refused. An engine that finds such
  clashes by itself can say more about them, and is asked first.
- With `only: ["quickfix"]` the core asks about one problem. Leave refactorings out then.

## Diagnostics

`check = "complete"` says that no diagnostic means the compiler accepts the file. The default,
`"certain"`, says that every error reported is real but some may be missing; `check` then points to
`verify`. **A false error is worse than a missing one**: an agent will try to fix it.

Problems of files that are not source files, such as the settings that a file is under, go into
`relatedDocuments` of the answer, for one file as the standard has it and for `workspace/diagnostic` too.

A `workspace/diagnostic` request has `files`, the URIs that matter, besides the standard's
parameters; an engine can look at those only. The report should list every file it checked, clean ones
with no items, and all severities. Files it leaves out are asked for one by one, which is slow but
never reports an unchecked file as clean. A `resultId` comes back in the next request's
`previousResultIds`, and a file listed as `"unchanged"` then keeps what was found in it, so checking a
project again can take milliseconds. A file that the language's own tools ignore, such as Go's
`testdata`, can be listed with `"kind": "unchanged"`; it is counted, but not checked unless named.

`severity`, `code`, `source`, `message` and `relatedInformation` are passed on. Files that belong to
several projects should be checked in each, with duplicates merged by the engine.

`window/showMessage` with type error or warning reaches the user as a note on `check` and
`status`, from then on. Use it when the project could not be read completely. What concerns one answer
only, such as that usages were matched by name, goes in a `semadex/note` notification (`{"message": text}`)
before that answer. `semadex/noticeOver` with the same text takes a `window/showMessage` back.

## Stubs

Two languages that compile to the same thing, as Java and Kotlin do, use each other's code. To
let engine A see the files of engine B, B writes them down in A's language, without bodies:

- A's `[[engine]]` has `stubs = { from = "b", request = "b/stubs", files = ["ext"] }`, where
  `files` are B's file extensions. `{stubs}` in A's `initialization-options` is the folder the
  stubs are in; A reads it as more source, and reports no problems of the files there.
- The core sends B the request with `{"dir": folder}` when a file changed. B brings the folder up
  to date and answers `{"loaded": bool, "created": [path], "changed": [path], "deleted": [path]}`.
  B is only started when there are files with those extensions, and not for stubs it made before.
- The first line of a stub is `//@ file:///path/of/the/source`. The line of a declaration ends
  with ` //@ line:character`, the place of its name in the source, counted from 0 in UTF-16.

With that the core leads from a stub to the source, asks both engines for usages, implementations
and callers, and renames in both languages. `crates/semadex/examples/toy_engine.rs` does it.

## Not there yet

- A `project` field on results, for files in several projects.
- Windows: the background process uses a Unix socket.
