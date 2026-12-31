# semadex

An IDE for AI agents: compiler-grade code intelligence over a CLI and MCP, light enough for a
2-core machine with 4 GB of memory. Website: https://mohammadmd1383.github.io/semadex/

> Early. Java, Kotlin, JavaScript, TypeScript, PHP, Go, Rust and Python work, with the gaps listed below.

```console
$ semadex refs 'StringUtils#isBlank'
$ semadex doc parseAnnotationWhere
$ semadex complete src/User.java:40:1 --expr 'user.getName().'
$ semadex check --changed
$ npm test 2>&1 | semadex trace
$ semadex history 'Cart#total' --patch
$ semadex flow src/cart.ts:12:total --from
$ semadex rename 'User#key' keyName --apply
$ semadex rename src/cart.ts src/shop/cart.ts --apply
$ semadex verify
$ semadex debug start --at 'src/cart.ts:12 if n > 3' -- npx vitest run cart.test.ts
```

- **No guessing.** An ambiguous name exits with 2 and lists the candidates, ready to paste.
- **Short answers.** Text by default, `--json` and `--yaml` on every command, lists cut at 50.
- **Edits are shown first.** Changes print a diff; `--apply` writes them all or none.
- **Always current.** Edit files with any tool; the next query sees the change.

`semadex --help` lists every command. A place is `file:line:name`, `file:line:column`, or a symbol:
`Type`, `Type#member`, `pkg.Type`, `file#name`.

## Install

```sh
curl -fsSL https://github.com/MohammadMD1383/semadex/releases/latest/download/install.sh | sh -s -- jvm js
```

On Windows (PowerShell):

```powershell
& ([scriptblock]::Create((irm https://github.com/MohammadMD1383/semadex/releases/latest/download/install.ps1))) jvm js
```

This puts the program in `~/.local/bin` (`%LOCALAPPDATA%\semadex\bin` on Windows) and adds the plugins named. Languages come and go with
`semadex plugin install php`, `semadex plugin list` and `semadex plugin remove php`; `install` also
takes the address or path of an archive or folder. Anyone can write a plugin for another language in a repository of
their own: `semadex plugin install owner/repository` gets it from there ([how](docs/plugins.md#publishing-a-plugin)).
[`examples/plugin-cpp`](examples/plugin-cpp) is a sample to copy: C and C++ with clangd. Linux on x86-64 and ARM64, macOS on Apple and Intel
processors, and Windows on x86-64. The tests of all languages run on Linux, macOS (Apple silicon), and Windows x64. No release has been
published yet, so for now build it:

## Build

```sh
cargo build --release
scripts/build-engines.sh     # all engines, several minutes each; or one: build-engines.sh js
```

On Windows (PowerShell):

```powershell
cargo build --release
pwsh -File scripts/build-engines.ps1   # all engines, or one: build-engines.ps1 js
```

## MCP

`semadex setup claude-code` connects this project to the agent, `--user` all of your projects. Also codex,
cursor, copilot, opencode, kilo, cline, antigravity, windsurf and aider-desk; without a name it says which
have it. By hand:

```json
{"mcpServers": {"semadex": {"command": "/path/to/semadex", "args": ["mcp"]}}}
```

## Skill for agents

`semadex setup AGENT` also gives the agent a [skill](https://agentskills.io): when to use semadex, how to work with
it, every command, and a file for each language of the project. Nobody has to write or update it. It is made from the
commands, MCP tools and plugins themselves, and semadex rewrites it when a new version or a plugin arrives, with the
next question in the project. In a project it can be committed: everybody gets the same text, and a newer version is
never replaced by an older one.

- `semadex skill` prints it, and `semadex skill DIR` writes it for an agent that `setup` doesn't know.
- `setup --no-skill` leaves it out, and `setup --remove` takes it away again.
- To write your own, delete the line `<!-- Written by semadex …`. The file then stays as it is.
- Where the variable `CI` is set, skills are not rewritten.

## Debugging

`debug start` runs a command until a breakpoint, an exception nobody catches, or its end, and shows
the place, the code, the variables and the calls. The program then waits for the next command:
`next`, `into`, `out`, `continue`, `eval`, `show --frame 2`, `break`, `stop`. A breakpoint is
`file:12` or the name of a function, `file:12 if n > 3`, or `file:12 log n, total`, which prints the values each time and goes
on. At the end it says which breakpoints were never reached. `debug attach PID` does the same with a
program that runs already, so far for Java, Kotlin, Go, Rust, PHP, Python, Node.js, Deno and Chrome, and
`debug stop` lets that one go on.

Works for:

- **Java and Kotlin**: `java`, `kotlin`, and the tests and programs that Gradle and Maven start, such as
  `debug start -- ./gradlew test --tests CartTest`. A test that fails stops where it fails, without any
  breakpoint. Kotlin's inline functions and lambdas are stepped through as written, and `eval` takes
  Java expressions and statements. Lambdas, `switch`, `try` and classes in them are compiled with the program's own
  JDK, and may use private members: `eval 'items.stream().filter(i -> i.price > 3).count()'`. In Kotlin code
  it takes all of Kotlin: `eval 'items.map { it.name }.sorted()'`. The compiler that Gradle or Maven has downloaded does
  what goes beyond simple expressions, which takes some seconds the first time in a place.
  `debug attach PID` joins a JVM that was started with
  `-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=localhost:5005`, also from `JAVA_TOOL_OPTIONS`.
- **PHP**, **Go**, **Rust** and **Python**, see [PHP](#php), [Go](#go), [Rust](#rust) and [Python](#python).
- **Node.js**: plain JavaScript, TypeScript run directly, and compiled or bundled code with source
  maps, also in processes that the command starts, and in worker threads, such as those of test
  runners. Attaching opens the inspector of a process with a signal, on port 9229, and closes it
  afterwards. The worker threads that run already are part of it, but not those that a worker started.
- **Deno and Bun**, such as `debug start -- deno test` or `debug start -- bun run dev`, and what these start.
  Bun from 1.4.5 on. Attaching works for a Deno that was started with `--inspect`.
- **Pages in Chrome, Chromium or Edge**: `debug start --at src/App.tsx:27 -- browser http://localhost:5173`
  opens the page in a browser of its own that nobody sees (`--headed` shows it), with breakpoints set
  before the first script. When the page has loaded, `debug eval 'document.querySelector("button").click()'`
  uses it, and stops where that hits a breakpoint; console and network errors are shown. Works with dev
  servers and with built sites that have source maps, but in minified code variables have their short names.
  Workers and frames are debugged too. `debug attach PID` takes a browser started with
  `--remote-debugging-port`.
- **Playwright and Puppeteer**: `debug start --at src/App.tsx:27 -- npx playwright test --timeout 0` stops in
  the test and in the code of the page it drives. The same for `next dev` and other servers, for the code
  that runs in them.

## Duplicated code

`semadex run duplicates` finds code that repeats, in one file or across files of all languages, also where names and
constants differ, and says which name stands for which. It lists first what is worth most to write once.
`--changed` tells only of files changed in git, a folder or file only of what is in there, and `--tokens 40` also finds
shorter pieces. It reads text, not types, and takes a second or so for a large project.

## Where a value comes from

`semadex flow src/cart.ts:12:total` follows a variable, field, parameter or the result of a function through the whole
project, in every language: what is assigned, passed and returned, as a tree with one line of code for each step.
`--from` shows only where the value comes from, `--to` only where it goes. The engine says what each name means, so
overloads and overrides are told apart. It ends where a value is computed, enters a library or is put in a collection,
and says so. It does not weigh conditions: it lists every way the value can take, not those of one run.

## Several projects in one folder

Projects of one repository may use each other without a common workspace, such as packages with `"file:../core"` or
crates with `path = "../core"`. `refs`, `rename`, `impl`, `callers` and `subs` then go on into the projects that use the
one you ask about, and name the files that they can't be sure about.

In a monorepo, or in a build with modules, each result has a `project` in `--json` and `--yaml`: the folder of the
package or module that its file is in, or `.` for the root. Without the word, all of them are in the root's project.

## Choosing checks

`semadex.toml` in the root of a project says what `check` tells, in the same way for every language. A check
has the name that `check` prints in brackets, or `*`, alone or at the end, for several. With `java:` or the id of
another engine before it (`semadex status` lists them), it is that of one language only.

```toml
[checks]
unused-import = "off"        # or hint, info, warning, error
"TS6*" = "hint"
"java:unused-local" = "error"

[[folder]]                   # patterns as in .gitignore; the last folder that has a file counts
paths = ["src/generated", "*.gen.ts"]
checks = { "*" = "off" }
```

To have a check only in some folders, turn it off in `[checks]` and on in a `[[folder]]`. This is about `check`;
`verify` and other tasks follow the settings of their own tools.

## Exit codes

| | |
|---|---|
| 0 | ok |
| 1 | nothing found, `check` found errors, or a task or debugged program failed |
| 2 | ambiguous, candidates on stderr |
| 3 | wrong usage |
| 4 | no plugin for this file, or the engine can't do this |
| 5 | file error |
| 6 | internal error |
| 7 | no answer within the seconds of `--within`; the engine goes on, so ask again later |

## How it works

The first query in a project starts a background process that keeps the language engines warm;
later ones take milliseconds. Engines stop after 5 idle minutes and the process after 15.
Together the engines may use half of the machine's memory, or `SEMADEX_MEMORY_MB`. Above that, one
that has grown since it loaded the project or that was unused for longest stops, and starts again
when it is needed. This counts the engines of all open projects and git worktrees. `semadex status`
shows what each uses.
Languages are plugins: a manifest and a native engine that speaks LSP. See
[docs/plugins.md](docs/plugins.md).

## Java and Kotlin libraries

Questions about the packages of a project, its libraries, or any jar or Maven coordinates are tasks.
`semadex tasks` lists them with their arguments.

| task | answers |
|---|---|
| `dependencies` | which modules and packages of the project use which, how often and where first, and packages that need each other, by the shortest circle; for one package, folder or file what it uses and what uses it. `--cycles` fails if there are any, for CI. It goes by the names in the code of both languages, so a type that is only inferred doesn't count |
| `unused` | code of the project that nothing uses, and code that only tests use. What an annotation, a configuration file or a text in the code may call counts as used, and so does the public code of modules that are published; `--public` lists that too |
| `affected-tests` | the tests that can notice what git shows as changed (`--since main` for a branch), or a change of `src/Cart.java:12`, nearest first, with the Gradle or Maven command that runs them. It goes through all callers and overrides, so for code that everything uses it names most tests |
| `generate` | has Gradle or Maven write the sources that the build makes, and says what is new. What a processor needs is compiled first; `-- ARGS` go to the build |
| `packages`, `why` | the libraries of the Gradle or Maven build, with the versions it chose and the modules that name them; and which modules and libraries need one of them, with the version that each asks for: `run why guava`. `--module app` asks about one module |
| `outdated` | libraries and plugins with a newer version in the repositories of the build, and the line that sets each, such as `gradle/libs.versions.toml:7`. A preview counts only for what is a preview already |
| `audit` | known vulnerabilities of the libraries, the version that fixes them and what brings the library in. It fails if there are any, for CI; `--severity high` leaves out lesser ones, and `--plugins` checks the plugins of a Gradle build too. The list is that of [OSV](https://osv.dev), of which the part for Maven Central (11 MB) is downloaded once a day, so nobody learns what your project uses |
| `coverage` | lines that no test runs, for each file, also only in `PATH` or only those changed `--since main`. With one of these it runs only the tests that can reach them; `--all` runs all, and what follows `--` goes to Gradle or Maven. The project needs no setup: JaCoCo's agent (900 KB, fetched once from Maven Central) is added from outside. An `inline` function of Kotlin can count as never run, since its code is in its callers |
| `profile` | which functions and lines take the time, make objects and wait for locks: `run profile java -jar shop.jar`, `run profile ./gradlew run`, `run profile test CartTest`, or `run profile 4711` for a JVM that runs already. `--seconds 10` in front ends a server, or says how long to watch one. Flight Recorder takes the samples, which every JVM from Java 11 on has |
| `api-diff` | what changed between two versions of a library, what of it breaks callers, and which of it your code or a library uses (`--used-by`), with what a Minecraft mod's mixins name |
| `since` | the first Java version that has a class or method of the JDK, and when it went; with `--history` the version of a library |
| `library-uses` | which libraries call, read, write or create something |
| `samples` | code of the libraries that uses something, with the lines around it |
| `flow` | how a compiled method ends: each `throw` and `return` with where the value comes from, and what it catches |
| `annotated` | classes and members of libraries with an annotation |
| `literals` | where a text comes from: strings in code, and property files |
| `resources`, `services`, `modules`, `manifest` | what else is in the jars |
| `mappings` | names of obfuscated code, one or all in a stack trace, from Tiny, ProGuard, SRG and TSRG files |
| `check-mods` | errors in the metadata of Minecraft mods: Fabric, Quilt, Forge, NeoForge and mixins |

`run find '$a.equals(null)'` lists code by its shape, however it is laid out, in both languages. `$a` is one expression,
type, statement or name, and `$$$a` any number of arguments, statements, members or parameters; the same name twice means the
same code twice. `run replace '$a.equals(null)' '$a == null'` shows what it would change, and with `--apply` writes it, with
imports and parentheses as needed, and reports new errors.

- Names mean what they mean in the project: `List<$t>` tells `java.util.List` from another `List`. A name written with its
  package, or `--at FILE:LINE`, settles which one. `Objects.hash($a)` also finds `hash(a)` where it is imported.
- `--where a=String` keeps places where `$a` has that type or one below it. In Kotlin only `String?` includes what may be `null`.
- A file or folder after the pattern limits it. Statements of Java want their semicolon. Annotations and modifiers of a
  declaration may be left out. A place where a comment or a value would be lost is named and left as it is.
- In Kotlin `f($a, $b)` also finds `f(1) { }`; arguments with a name are found by `f(name = $a)` or `f($$$a)`. In a string
  `$a` stays Kotlin's; `"${$a}"` has a placeholder.

`fixes` on the name of a class or function offers a test for it. A new class goes where the build looks for tests, with one
failing test for each function that a test can call. It has the framework (JUnit 4 or 5, TestNG, `kotlin.test` or Kotest) and
the kind of name that the module's other tests have, or else what the build file names. Where `CartTest` exists, a function of
`Cart` gets a test in there.

## How much `check` finds in Java and Kotlin

Java is understood from 8 to 27, with the preview of primitive types in patterns.

`scripts/compare-check.py` plants random mistakes in a real project (a wrong argument, a missing import, another
return type and so on) and compares `check` with the compiler. This is the sum of three runs with 100 Kotlin or 241 Java
files each:

| Project | Compiler | Planted mistakes found | All lines with an error found |
|---|---|---|---|
| commons-lang 3.20.0 | javac | 815 of 839 (97%) | 2,110 of 2,258 (93%) |
| Exposed 1.0.0 | kotlinc 2.4.20 | 381 of 439 (87%) | 908 of 1,200 (76%) |

The last column counts the errors that follow from a mistake elsewhere too. What `check` still misses:

- Kotlin: arguments whose type only full inference shows (type parameters, lambdas), "cannot infer type",
  a call that only a private overload takes, and names, overrides and conditions that follow from another error.
- Java: lambdas and method references whose target type an error made unknown, checked exceptions in lambdas, and the
  bounds of inferred types.

`verify` runs the compiler and finds those.

Beyond what a compiler says, `check` warns about code that never does what it says: about 40 kinds of mistakes in Java and
36 in Kotlin, such as an element removed in the loop over its list, `trim()` whose result nobody takes, `equals` without
`hashCode`, a pattern that throws, a file that is never closed, `return` in `finally`, or an `async` that nobody awaits.
What nothing uses is a hint (`check --severity hint`). `@Suppress` and `@SuppressWarnings` with IntelliJ's names count.

## Known gaps in Java and Kotlin

- Projects are read from Maven, Gradle, Bazel (`MODULE.bazel`, `WORKSPACE`, `BUILD(.bazel)`, `maven_install.json`),
  Ant (`build.xml`, `ivy.xml`, `build.properties`), and Amper (`project.yaml`, `module.yaml`, `gradle/libs.versions.toml`).
  Dependencies for Bazel, Ant and Amper are resolved from local caches (Maven, Gradle, Ivy, Amper, Coursier, `bazel-bin`,
  local jars); any artifact not cached locally is noted and left out of unresolved-symbol errors.
- Code that a build step writes (KSP, annotation processors, protobuf, OpenAPI) is unknown until that ran. Names that may come from
  it are no errors until then, and `check` names the modules. `run generate` runs only those steps of the Gradle or Maven build,
  and what they or any later build write is known at once.
- When a library can't be downloaded, `check` names it and leaves out what may come from it.
- `format` for Kotlin needs nothing else installed. It writes what the project's own ktfmt or ktlint would, with the
  settings from Gradle, Maven, Spotless and `.editorconfig`; rule sets from other jars are left out. A project without
  either gets ktlint's rules in IntelliJ's code style, which leave most lines as they are.
- Kotlin refactorings so far: rename, extract to a variable, constant, function, parameter or property,
  inline a variable, property or function, change a signature with all calls, delete what nothing uses,
  move a declaration to another file, implement and override members, and a dozen conversions, such as
  `if` to `when`, extract an interface or a superclass, move members up or down a class, invert a boolean, put
  parameters into a class (`--name 'Range(from, to)'`), and give a type a name (`typealias`). They refuse what would change
  the program.
- `fixes` on a Java declaration or selection extracts to a variable, constant, field, parameter, method or
  interface, inlines and generates members; `--name` names what it makes.
- `fixes` on the name of a Java declaration also:
  - changes the signature with all overrides and calls: `--name 'b, a, int count = 1'` keeps the parameters that
    are named, in that order, and gives new ones a value for the calls; `--name 'public long sum(int from)'`
    writes the whole signature. A new checked exception goes into the `throws` of the callers that don't catch it.
    Or it puts parameters into a record: `--name 'Range(from, to)'`.
  - moves a class to another package or into another class, a static member to another class, an instance
    method to one of its parameters or fields: `--name` is the target.
  - moves members up and down, or into a new superclass: `--name 'Base(id, abstract total)'`.
  - turns a boolean around, and deletes what nothing uses.

  Each says why when it refuses, for example where Kotlin code uses the declaration.
- `rename OLD_PATH NEW_PATH` moves a file or folder with its `package` line and every import. For Java it refuses
  and lists the places that could no longer see each other. `rename com.shop.cart basket` renames a package of
  Java and Kotlin, with the ones below it and its folders in all source roots.
- `rename src/Cart.java src/Cart.kt` turns a Java file into Kotlin: properties, a companion object, `when`, `?` where
  something can be `null`. Without `--apply` it shows the difference. Java code that uses the class still compiles.
  What Kotlin has no way to say is refused with its line. Generic calls whose types Kotlin can't work out may need a hand.
- Kotlin refactorings change the Java code that uses the declaration too: calls and overrides for other parameters, the
  opposite of a boolean, and imports and `UtilsKt.` for a move. What has no way to be written in Java refuses and names the
  place there: inlining, a class for the parameters, a new parameter whose value is more than a constant, and a type
  that isn't a basic one or written with its package. Java refactorings refuse where Kotlin code uses the declaration.

## JavaScript and TypeScript projects

These tasks answer for a whole project or package, all but `tests` in a second or two:

| task | answers |
|---|---|
| `unused` | exports and files that nothing uses, and what only tests or only its own file uses. Follows re-exports, `package.json`, scripts, pages, globs and what the common frameworks load by its place |
| `affected-tests` | the test files that a change can break, the nearest first: of what git shows as changed, since a commit (`--since`), or of a file, or the function at `FILE:LINE`. It goes by function, so that one changed helper does not bring every test that loads its file |
| `tests` | runs test files, one test (`FILE:LINE`), or only those that a change can break (`--affected`), with the project's own Vitest, Jest, Mocha or `node --test`, and tells just the failures: name, place, message |
| `coverage` | lines that no test runs, for each file, also only in `PATH` or only those changed `--since main`. With one of these it runs only the tests that can reach them. For Vitest (with its `@vitest/coverage-v8` or `-istanbul`), Jest, Mocha, `node --test` and Deno |
| `profile` | `run profile FILE`, a script of `package.json`, any program that runs in Node, Bun or Deno, or `run profile test FILE`: which functions and lines take the time, over all processes and workers and by the lines of the TypeScript. `--seconds 10` in front ends a server, or a loop that never ends |
| `typescript` | turns the JavaScript of a folder or the project into TypeScript; `--apply` writes it |
| `verify` | the project's own TypeScript over all of it. In plain JavaScript Node reads every file, and a monorepo without a `tsconfig.json` at its root has each package compiled |
| `dependencies` | which folders and files use which, how often and where first, and those that need each other; for one file or folder what it uses, what uses it, and its packages. `--cycles` fails if there are circles, for CI |
| `api-diff` | what breaks between the installed version of a package and the newest or another one, and where the project uses it: `run api-diff zod@4`. `--used` shows only that |
| `install`, `add`, `remove`, `update`, `why`, `outdated`, `audit` | the package manager of the project, whichever it is |
| `import-cycles` | files that need each other while they are loaded, with the line of each import |
| `package-api` | what an installed package exports, or the declaration and comment of one export or `Class.member`, also an inherited one |

In CommonJS files `unused` counts what is written as `exports.a = ..` or `module.exports = { a, b }`, unless somebody
uses the whole object. It also lists the packages in each
`package.json` that no file names, no config knows by a short name, no script runs, and no other package asks for.

`check` of plain JavaScript needs no settings: names that nothing defines, assignments to constants, imports and
exports that aren't there, members that a value surely lacks, and what throws whatever the values are: a class called
without `new`, a loop over a plain object, a missing `super()`, a `const` used above its line, a broken `new RegExp("(")`. It knows the globals in ESLint's settings, `/* global */`
and `// eslint-disable`, and what other scripts of a page define is no error. Node's types are fetched once, into
`~/.cache/semadex`, where `@types/node` isn't installed (`SEMADEX_NO_FETCH=1` turns that off).

`check` warns about code that runs but can't do what it was written for, in JavaScript and TypeScript: a condition
that was asked before, `=` where `===` was meant, a `map` callback without `return`, a text method whose result is
dropped, both branches the same, the same operand twice, an async Promise executor, and the like. The rules have the names
of ESLint, so `eslint-disable` comments and rules that are off in the project's settings count.

`check` also reads each `package.json`: keys, versions and ranges, files in `exports`, `main` and `bin` that aren't
there, scripts that call a missing script or file, and packages that aren't installed. `def`, `refs`, `doc` and `rename`
work on its scripts and dependencies, such as `semadex refs package.json#test:unit`.

Packages that aren't installed or built give one note with the command that installs them. What follows from it is left
out, and so are test cases that the settings of ESLint or Prettier ignore and no `tsconfig.json` includes.

## Known gaps in JavaScript and TypeScript

- `rename OLD_PATH NEW_PATH` corrects imports, `require`, `vi.mock` and the like, `new URL(.., import.meta.url)`,
  paths in `tsconfig.json`, and imports in Vue, Svelte, Astro and MDX files. In `package.json`, CI files and other
  settings it corrects paths that lead to the file from there; a note says where else the old path is named.
  A file that leaves its SvelteKit app keeps its `$lib` imports.
- `rename a.js a.ts` turns the file into TypeScript: types from JSDoc comments (with
  `@typedef`, `@callback`, `@template`, `@overload`, `@import`, `@enum`, casts and `@implements`) or Flow
  annotations move into the code, what a class sets
  on `this` is declared, and `require` and `module.exports` become `import` and `export`. Imports keep `./a.js`
  unless the project writes `.ts`. Parameters without
  a comment get the type that calls pass, where all agree. A note says what stays and why.
- Files with Flow types (`// @flow`, `.flowconfig`, `.js.flow`, and Flow comment types `/*:: ... */`) are
  checked and understood for `def`, `refs`, `doc`, `outline`, `search`, `rename`, `complete`, `callers`,
  `callees`, `supers`, `subs`, and graph tasks (`unused`, `dependencies`, `affected-tests`). `.flowconfig`
  `[ignore]`, `[untyped]`, `[libs]`, `all=true`, `module.name_mapper`, and `$FlowFixMe` / `$FlowExpectedError`
  suppressions count, and `verify` runs `flow check` when Flow is installed.
- `run typescript [PATH..]` does that for a folder or the whole project, each file after those it imports, and
  first turns functions that build objects (`A.prototype.b = ..`, `util.inherits(A, B)`) into classes. Without
  `--apply` it only lists them, with what is in the way: a call without `new`, or code that goes through the
  prototype. For one function there is "Convert to a class" among the refactorings.
- `run find '$a.indexOf($b) !== -1'` lists code by its shape, however it is laid out. `$a` is one expression, type,
  statement or name, and `$$$a` any number of arguments, statements or attributes; the same name twice means the
  same code twice. `run replace '$a.indexOf($b) !== -1' '$a.includes($b)'` shows what it would change, and with
  `--apply` writes it, with the imports it needs, and reports new errors. Names mean what they mean in the project:
  `sum($a, $b)` leaves another `sum` alone, and `--at FILE` settles a name that means several things.
  `--where a=string` keeps places where `$a` has that type. A file or folder after the pattern limits it.
  `if ($a) $b; else $c` wants its semicolon. A place where a comment would be lost is named and left as it is.
- Refactorings so far: rename, extract to a constant, parameter, field, function, method, type or interface
  (from a class), extract members to a new superclass or pull them up to the one there is, push them down to
  the subclasses, make a method static, turn a static method into a function, invert a boolean, take an object
  apart where it is received, inline a variable, function or method (longer ones go before the statement with
  the call, and names that clash get others), move declarations to another file (`import` and `export`, or
  CommonJS with `require`; `--name` is the file, beside this one or as `src/a.ts` from the top), change a
  signature with all calls, turn its parameters into one object, delete what nothing uses, write out a return
  type, turn a property into a getter and setter, join overloads into one signature, and convert between default and named exports (with every
  import), namespace and named imports, sums of strings and template strings, `a && a.b` and `a?.b`, function
  declarations and arrow functions, arrow functions with and without braces, and chains of `.then`, `.catch`
  and `.finally` that a function returns to `await`. They refuse what would change the program. In rare cases, mostly where a type was inferred from its surroundings,
  the result needs a type annotation; `check` shows where.
- Quick fixes exist for about 90 errors. Of those that TypeScript 6 had, these are left out: installing
  types for a package and changing `tsconfig.json` (the error says what to do), `@override` comments, and hints that are not errors.
- Every script in `package.json` is a task, next to `install`, `packages`, `outdated` and `audit`.
  Those of a package in a monorepo run as `semadex run packages/a:test`.
- `check` warns about packages that are used but not named in `package.json`; `run unused` lists named
  ones that nothing uses.
- `check` also warns about nine kinds of mistakes that only types show, such as a promise nobody
  awaits (from typescript-eslint, in TypeScript files only). ESLint and Oxlint disable comments
  count. So do their configuration files: a rule that is off there is off here, and any of the 62 rules of
  typescript-eslint that need types can be switched on there. The files are read, not run, so presets and
  what they work out are not followed. All other rules come from the project's own `lint` task.
- `check` also reports mistakes in the `tsconfig.json` that a file is under: options that do not exist, types that are
  not installed, a config to extend that is missing, and options that the project's TypeScript has given up.
- A file that no `tsconfig.json` includes is checked with the options of the nearest one. What depends on
  options is left out, and errors in types are warnings marked as a guess.
- A package of the project that is not built yet is read from its sources, so a fresh clone can be checked after
  `npm install` alone. For files that a tool writes, such as `.nuxt` or Prisma's client, `check` names the command
  that makes them and leaves out the errors that follow from their absence.
- A check of a whole project uses up to three type checkers at a time, as many as there is free memory for.
  VS Code (15,658 files) takes about a minute and 3.1 GB on 2 cores; TypeORM (3,620 files) 7 seconds.
- `refs` and `rename` of a property know the strings that name it: `Pick<T, "name">`, `const k: keyof T = "name"`,
  `get(t, "name")` with `K extends keyof T`.
- `callers` of a component are what shows it, also through `memo` or `forwardRef`;
- `refs` and `callers` of a method leave out calls that can only reach a class beside its own;
  `rename` changes all that override the same method, as TypeScript requires.
- `verify` needs a `tsconfig.json` in the project root and TypeScript installed. Without one,
  `semadex run packages/a:verify` checks one package.
- In Vue, Svelte, Astro and MDX files `refs` and `rename` find what is imported there, in scripts and
  in markup. Everything that needs types is missing in them: checks, members, their own functions.
- A folder with a `deno.json` needs no `tsconfig.json`. `npm:`, `jsr:` and `https:` imports, import maps,
  workspaces and `vendor` are followed into what Deno has fetched, and `Deno` and `node:` have the types of
  the Deno that is installed. Copies with readable names are in `~/.cache/semadex/deno`. `verify` runs
  `deno check`, `tests` runs `deno test`, and the `tasks` of deno.json are tasks here too. `// @ts-types`
  above an import counts for every import of that name.
- With Yarn Plug'n'Play, the packages that are looked at are unpacked to `~/.cache/semadex/yarn`, where
  their files can be read. Imports that a package does not list are errors, as Yarn has it.

## PHP

PHP 7.4 to 8.6, with or without a `composer.json`. Below a `composer.json`, files ending in `.phtml`, `.inc`,
`.module`, `.install`, `.theme`, `.profile` and `.engine` count too.

- `check` calls something an error only if PHP refuses the code or fails on that line. What
  depends on a value or on a type that only a docblock gives is a warning or an info. It knows the rules
  for overriding methods, properties and constants, also those that only a newer PHP than yours has,
  which are warnings.
- `check` also finds code that runs but can't do what it was written for: a key, case or condition given
  twice, `=` where `===` was meant, a format or pattern that PHP can't read, an exception that is made
  and not thrown, an attribute in the wrong place, a value that nothing uses.
- `check` tells comparisons that the declared types settle, such as `preg_match(…) === true` or `=== null`
  on what is never null.
- `check` knows how many arguments PHP's own functions and methods take, and tells constants that nothing
  defines. When the packages of `composer.json` aren't installed, it says so once per file.
- `doc array_map`, `doc 'DateTimeImmutable#modify'`, `refs`, `impl Countable` and `search` also
  know what PHP and its extensions bring.
- For a misspelled function, class, member, constant, variable or named argument `check` tells the name
  that was probably meant, and `fixes` puts it there.
- Reads `.phpstorm.meta.php` of the project and its packages: what a container gives for a name, the
  type of an argument handed back, the values an argument takes or a call gives, calls that never return.
- `check` also reads the HTML, CSS, JavaScript and SQL in a PHP file: around the PHP code, in heredocs
  named `HTML`, `CSS`, `JS` or `SQL`, and in queries. It tells mistakes in how they are written, and
  only where nothing that PHP prints there could make them right. It doesn't know the tables of the
  database, so names in a query are not checked. A script that a browser can't read is an error if no
  PHP is in it, all else is a warning.
- `verify` runs the project's PHPStan or Psalm, or `php -l` on every file if it has neither.
- `run test`, `run lint` and `run format` use the project's own PHPUnit or Pest, and Pint,
  PHP-CS-Fixer, PHP_CodeSniffer or Mago.
- `run packages`, `run outdated`, `run audit`, `run why PACKAGE` and `run why-not PACKAGE VERSION` ask
  Composer; each script in `composer.json` is a task too.
- `run add monolog/monolog`, `run remove`, `run update` and `run install` change the packages; `run package-api psr/log`
  lists what a package offers, and `run package-api psr/log LoggerInterface` all members of one class.
- `run run bin/import.php` runs a script and tells every warning with its place; `run fix` runs the project's Rector.
- `run tests tests/CartTest.php:12` runs one test, `run tests CartTest` those of a class, and `run tests --affected`
  those that can notice what changed. It tells only what failed: the place, the name and the message.
- `run coverage` tells for each file which lines no test runs, and with `--since main` only the lines
  changed since then. With a path or a commit it runs only the tests that can get there; `--all` runs all. It needs PCOV or Xdebug, and PHPUnit 8 or Pest 1 or later.
- `run affected-tests` names the tests that can notice what changed since the last commit, or
  `--since main`, or that use the files you give, or the line in `src/Cart.php:42`, with the command for
  each test file. Calls are followed
  through interfaces, traits, callbacks and data providers, but not through data files that a test reads.
- `run unused` lists classes, functions, methods, properties and constants that nothing uses, and those
  only tests use. What a library offers counts as used; `--public` lists that as well. What a string, a
  computed name, a template or a call on an object of unknown type may mean is only counted; `--json` names it.
- `run tainted` tells where something that a visitor sends (`$_GET`, `$_POST`, `$_COOKIE`, `$_FILES`, headers, the body
  of a request) gets unchecked into SQL, HTML, a command, `eval`, a file name, a redirect or `unserialize`, with
  every step on the way. It follows calls, properties, closures and included files, and knows what makes a value
  harmless: casts, `htmlspecialchars`, `basename`, a check with `in_array` or `is_numeric` and more. `--only sql,html`
  keeps some kinds. What went through a property or a global variable may be another object's, so it is only counted;
  `--kept` lists it. Frameworks are not known yet, and an empty list is no proof that the code is safe.
- `run find 'count($a) === 0'` lists code by its shape, however it is laid out; every variable stands for any
  expression, `...$rest` for any number of arguments or statements, and `count` is the function that the code around
  means. `--type 'a=App\Cart'` keeps the places where `$a` is of that class. `run replace 'count($a) === 0' '$a === []'`
  shows what it would change, and with `--apply` writes it and reports new errors. It adds parentheses and full names
  where they are needed, and leaves a place alone, with the reason, where PHP would refuse the new code or a comment
  would be lost.
- `run dependencies` tells which namespaces use which and which packages, every cycle between them with the
  use that is easiest to give up, and packages that `composer.json` lacks or doesn't need. Give it a
  namespace, a file or a folder, and it lists every place where that and the rest use each other.
- `run profile bin/import.php` or `run profile vendor/bin/phpunit` runs it and tells which functions and
  lines take the time. It needs Xdebug 3.
- `run api-diff vendor/name:3.0` compares the installed version of a package with another one, tells
  what breaks callers and what breaks subclasses, and where your code uses it (`--used` for only
  that). Types that only a comment gives are not compared.
- `fixes` on the name of a function or method changes its signature with all calls, or deletes it
  when nothing uses it; on the name of a class it also overrides inherited methods. They refuse,
  and name the place, where a call might be missed: a value of unknown type, a computed name.
  Arguments are still computed in the order they were: `f(x(), y())` becomes `f(a: x(), b: y())`
  when `$a` and `$b` change places.
- A class named in a string, such as `'App\Mail\Mailer'` or `'App\Mail\Mailer::send'`, is a usage
  of it, and `rename` changes it. A name without a namespace is any word, so it is left alone.
  Members named in `method_exists($a, 'send')`, `new ReflectionMethod(A::class, 'send')` and the like are usages too.
  A variable keeps its name, with the reason, where `$$x`, `get_defined_vars()`, `extract()` or `global` needs it.
- `rename` of a method, property or constant that overrides another one starts at the top and changes all of them.
  Notes tell what it leaves alone and may mean the same: a call on a value of unknown type, a function named
  in a string, a key that `compact()` makes. What PHP or a package declares is refused.
- `rename src/Cart.php:3:11 Shop`, on a word of the `namespace` line, renames that part of the namespace everywhere,
  moves the folder and changes `composer.json`.
- `rename OLD_PATH NEW_PATH` moves a file or folder with its namespace, its class and every use, and
  changes the paths in `require`, after `__DIR__` and in `composer.json`.
  Names that a program puts together at run time are not found.
- `fixes` on a name that nothing declares creates the class, method, property, constant or function,
  with types taken from how it is used. A body that has to return something throws until it is written.
- `fixes … --name` names what an extract refactoring makes. "Extract function" declares a native
  type only where the source proves it, and refuses code it can't move without changing what it does.
- `fixes` on a member also pushes it down to the subclasses, pulls a method up, makes it static, or
  moves it: a static member, constant or function to the class that `--name` gives, an instance
  method to the class of one of its parameters. "Introduce parameter" on a selected constant value
  makes it the default of a new parameter.
- "Extract a superclass" on selected members moves them to a new abstract class, in a file of its own
  where Composer finds it. It refuses what would need something that stays behind. On the name of a
  class it makes an empty one, to pull methods up to. Inherited properties come first where code
  lists them, as in `json_encode`.
- "Encapsulate" on a public property makes it private and turns every use into a call of a new getter or
  setter. What reads all public properties at once, such as `json_encode`, no longer sees it.
- "Inline all calls" refuses when a call on a value of unknown type, or by a computed name, may
  reach the method too. "Extract variable" refuses where a call would run before another one that
  now runs first, unless neither can notice; it names the one to extract first.
- `debug` needs Xdebug 3 in the PHP that runs, and works with scripts, PHPUnit, Composer scripts and
  `php -S`. Without breakpoints it stops where an exception is thrown that no `try` around it
  catches. `debug pause` needs Linux and Xdebug 3.5.
- `debug attach PID` joins a running script, worker or server that has Xdebug loaded with
  `xdebug.mode=debug`. On Linux with Xdebug 3.5 it connects at the next line that PHP runs, and in each
  request of a server. With an older Xdebug, or on macOS, the program has to connect by itself, with
  `xdebug_connect_to_client()` (Xdebug 3.1 or later) or in a request with `XDEBUG_SESSION=1`.

Known gaps:

- No framework support yet. Calls through a Laravel facade or container are mostly not checked,
  and a few get false errors.

## Go

Needs Go 1.26 or newer on the path. The project itself may be for any version of Go.

- `check` uses the type checker of the Go team, plus their analyzers and staticcheck's. In our tests
  it found every one of 1,755 planted compile errors.
- `check` also warns where a result is used although its call failed, so that it is nil, or before
  anything looked at the error. It reports little, and that is nearly always right.
- The first `check --all` of a project takes as long as a build (Hugo: 55 s on 2 cores) and is
  remembered; later ones take a second or two.
- `run test`, `build`, `format`, `lint`, `tidy`, `race`, `cover`, `bench`, `generate`, `fix`, `update`,
  `vendor`, `add`, `remove`, `packages`, `outdated`, `why`, `run` and `package-api` call the project's own Go.
  `lint` is golangci-lint where the project configures it.
- `run tests` runs a file, a folder, a test by name or by its line (`store/get_test.go:31`, also a subtest), or with
  `--affected` or `--since main` only what a change can break, and tells just what failed: the place, what the test said
  and for a panic the calls in your code. `--times 20` finds tests that fail now and then, and says how often.
- `run coverage` runs the tests and lists for each file the lines that none of them ran; `--since main` looks only at the
  lines that changed. With a path or a commit it runs only the tests that can get there.
- `run audit` tells which known vulnerabilities the code can reach, by which calls, and the version that mends them.
  govulncheck is built in. It asks vuln.go.dev for the list, and sends no code there.
- `run api-diff github.com/go-chi/chi/v5 v5.2.0` tells what another version of a library takes away or changes, and where
  your code uses that; without a version it takes the latest, and `--used` leaves out the rest. `run api-diff` alone
  compares your own module with its last tag, or `--since COMMIT`, for the next version number.
- It counts in SQL: a query for `database/sql`, sqlx or pgx that gets more or fewer values than it has placeholders, and a
  `Scan` that reads another number of columns than the query gives, fail every time they run. Queries that are put
  together at run time are left out.
- It also finds files, connections, responses and rows that are not closed on every path, through the
  project's own functions, and offers to close them.
- Files for other systems and build tags are part of it: `check --all` checks up to 12 other builds
  that the files ask for, and references, renames and refactorings reach them. Where a system breaks much of the
  project, that is one line, as it may not be meant for it. A rename on Linux
  changes the Windows file too.
- `run nil` follows nil values through functions and packages, with Uber's NilAway, and shows the way
  each took. It doesn't see every guard, so take the list as places to look at. The first run in a
  project compiles all its packages: 32 seconds for Hugo, then only what an edit reaches.
- Templates of `text/template` and `html/template` belong to the program: where Go code loads one and
  gives it data, `check` finds fields, methods and functions that don't exist, and definition, hover,
  references and rename go from template to Go code and back.
- `rename OLD_PATH NEW_PATH` corrects imports, package names that follow their folder, and relative paths
  in `go.mod` and `go.work`, for other systems too. A single file can go to another package: what it and
  the others use of each other gets the right qualifier. That needs exported names and no import cycle,
  otherwise it says which name is in the way.
- A repository with several modules needs no `go.work`: where they use each other through `replace` with a
  folder, references, renames and refactorings reach all of them, and one engine serves them.
- With cgo, the names after `C.` lead to the C code, and errors of the C compiler are shown at their
  place in the comment above `import "C"` or in the C file. A tag that asks for a C library you don't
  have is no error. `rename` on such a name or a field of a C struct changes the project's C code as well; it refuses for
  names of libraries, and where a macro makes the name out of parts.
- A project that has no `go.mod` because Bazel builds it with rules_go is read through Bazel, with the code that its rules
  generate. `run build`, `test` and `verify` call Bazel, with targets after `--`. That runs the rules of the project, and
  the first time takes as long as they do. For another way to list packages set `GOPACKAGESDRIVER`, or `off` for none.
- `go.mod` and `go.work` have an outline, `refs` on a module lists its imports, `def` opens its own `go.mod`, and `doc` tells
  why it is needed.
- `run find 'fmt.Errorf($*args)'` lists code by its shape, however it is laid out and whatever a file calls the import.
  `$a` stands for one expression, type, name or statement, `$*a` for any number, and `${a:error}` for an expression of
  that type. Declarations work too: `func ($_ $t) Close() error { $*body }`. What a pattern leaves out, such as `else`,
  must be missing in the code.
  `run replace '${e:error} == ${x:error}' 'errors.Is($e, $x)'` shows what it would change, with the errors that would
  bring, and `--apply` writes it. Imports, parentheses and comments are taken care of; generated files, and places
  where a comment would get lost, stay as they are and are listed. A file or folder limits both, and `--at FILE`
  settles a name such as `rand` that means several packages. Files for other systems and build tags are included.
- `run dependencies` shows which packages use which, how often and where first, and folders that need each other, which
  Go allows although packages can't. `--depth 1` sums up folders, `--cycles` shows only the circles. For a package, file
  or folder it lists what that uses, inside and outside of the project, and what uses it.
- `run unused` lists code that nothing uses, or only tests, also when it is used only by other unused
  code. What other modules could use is left out, unless you add `--public`.
- `run affected-tests` names the tests that a change can break, as `go test` commands: of the lines
  git shows as changed, since a commit (`--since`), or of files or `FILE:LINE` you name. It follows calls and
  not only packages, so it often names a few tests where go would run all.
- `run profile ./cmd/server ARGS` builds a program, runs it and tells which functions and lines take the time, make objects
  and hold locks others wait for. `run profile test ./store -bench Get` does it for tests and benchmarks, and
  `run profile http://localhost:6060` for a running program with `net/http/pprof`. `--seconds 10` in front ends a server.
  Nothing changes in the project: what writes the profile is added only while building.
- `debug start -- dlv core ./server core.1234` looks at a crash afterwards, on Linux: the place, the values and the calls of
  every function in the file that a program with `GOTRACEBACK=crash` leaves behind where `ulimit -c` allows it. Delve
  need not be installed.
- `fixes` at an error offers, besides what gopls has: declare the missing field, method or parameter, take or ignore the
  results of a call, add or leave out results of a `return`, convert to the wanted type, add or remove `*` and `&`, the
  name that was probably meant, and more. `doc len` and `doc builtin.append` answer for what the language has built in.
- `fixes` offers, besides what gopls has: change signature through interfaces, safe delete, extract
  interface or type, constructor, inline everywhere, move to another package, handle an ignored
  error, surround with or take out of `if`, `for` and functions, make a function a method and back, put parameters
  into a struct, make a value a parameter that callers pass, hide a field behind a getter and a setter, write a test with
  a table for its cases, turn a yes/no function or variable around with its name and all uses, make a switch of an
  if and back, join and split ifs. Inlining the only use of a variable removes the
  variable, and is refused where code would run at another time. The result is compiled before it is
  shown; a refactoring that would break the project is refused with the error.

Known gaps:

- In files that need C for another system, what depends on C names is not checked. In those that merely
  say which systems they are not for, missing names are not reported, since that may be on purpose.
- Changing a signature refuses where it can't be sure, for example when a call whose results change is
  on the right of `&&` or in the condition of a loop. The message names the place.
- Moving code to another module adds the libraries it needs to `go.mod`. With a `go.work` file, lines
  for your own modules are not added, because they find each other without.
- The debugger runs `go test` of one package, `go run`, and programs that are built already, and
  attaches to running ones. Those are usually optimized, so some variables are missing; build with
  `-gcflags='all=-N -l'` to see all. On Linux attaching may need `kernel.yama.ptrace_scope=0` or root.
  On macOS it needs Xcode's command line tools, and the system may ask for a password until
  `sudo DevToolsSecurity -enable` has allowed debugging.
  `eval` can call only functions that the program uses itself, and not those that may keep a pointer
  to a value on the stack. It says so then.
- C code doesn't say which struct a field is of: `refs` on one lists every field of that name in C files, and renaming is
  refused if several structs have it.
- In a Bazel project, moving a file or adding one doesn't change the BUILD files; Gazelle does that. `run tests`,
  `coverage` and `api-diff` need the go command.
- Names that Go declares are renamed in assembly too, for all processors. Changing the signature of a
  function written in assembly is refused, and so is renaming what only assembly knows.
- Templates are checked only where the code shows how they are loaded, so not behind the loaders of web
  frameworks, and in tests only where the test fails if the template does.

## Rust

Any project with a `Cargo.toml`, with the toolchain it asks for. The plugin also needs Rust 1.101.0
with `rust-src`, which `build-engines.sh rust` adds next to yours: the index is written by that compiler.

- Without Cargo it works for single files built with `rustc`, for scripts with their `Cargo.toml` at the top, and for
  projects described by a `rust-project.json`, the file that rust-analyzer reads. `rules_rust` of Bazel and `rust-project` of
  Buck2 write one; the message says how when it is missing. Files are read, changed, tested and debugged where they
  are. Behind the scenes a copy in `~/.cache/semadex/rust` gives Cargo what it needs.
- `check` is `cargo check` for all targets, with the compiler's own suggestions as `fixes`. It says so
  when a file was not checked, because no target includes it or a crate it needs is broken.
- `check` reads `Cargo.toml` too. What Cargo says, warnings included, is put on its line, also when Cargo stops there and
  compiles nothing. Beyond that it finds dependencies that no code names, those that only tests need, files that
  don't exist, and features that turn nothing on. `fixes` corrects a misspelt key, removes a dependency or moves it.
- `outline`, `def`, `doc` and `refs` work in `Cargo.toml`: `doc Cargo.toml#serde` tells the version, its features and which
  are on. `rename Cargo.toml#fast quick` renames a feature in every manifest and `cfg` of the workspace.
- `run audit` looks the crates of `Cargo.lock` up in the RustSec advisories: what is known, who needs the crate, which
  version mends it, and whether your code names the function in question. It fetches the whole list once a day and
  sends nothing about the project. Entries ignored in `audit.toml` or `deny.toml` stay ignored.
- `run build`, `test`, `lint` (Clippy), `format`, `doc`, `bench`, `run`, `fix`, `add`, `update`, `tree` and
  `clean` are Cargo's. `run why -- CRATE` tells who needs a crate, `run info -- CRATE` its versions and features. `semadex expand` shows the code a macro makes.
- The first query in a project builds an index, which takes as long as a clean `cargo check` or a bit
  more; it is kept in `target/ridx`. Refactorings start rust-analyzer for as long as they are asked for,
  which needs 1 to 2.5 GB. Each is compiled before you see it, in a mirror of the project inside `target/semadex`:
  imports it lacks are added, and one that would break the code is refused with the compiler's reason. The first time
  this compiles your own crates once more (14 s for Tokio), later only what the change touches.
- The first index takes as long as compiling the project. Meanwhile `check`, `outline` and searching for a name of the
  project answer already, and what has to wait says how far the index is.
- `fixes` on the name of a function where it is declared changes its signature, in its trait and all `impl`s too, with
  all calls: `--name "b, a, c: u8 = 1 -> String"` puts `b` first, adds `c`, for which callers pass 1, and changes the
  result. It refuses, and names the place, where a removed parameter is still used, the function is passed on as a
  value, or a macro reads the call in its own way.
- `fixes` on the name of an item where it is declared also moves it, with its `impl` blocks, to another module:
  `--name src/cart.rs` or `--name crate::shop::cart`, new or not. Paths and imports follow in every file, private
  parts that are still used become `pub(crate)`, and a public item stays reachable from its old module when the
  new one is private. It refuses when a name would mean something else there.
- `fixes` on the trait's name in `impl Trait for Type` overrides default members: `--name "size_hint, count"`. Without
  names it lists what there is.
- `fixes` on the name of a function writes a test for it, where the module has its tests or in a new `mod tests`. The test
  makes what the function takes, an object with `new` or `default` for a method, and leaves a `todo!` for what it should
  give and for values that nobody can guess. It compiles, and `--name` gives it another name.
- `fixes` on a method pulls it up. From `impl Type` it goes into a trait that the type implements in the same file: the
  trait declares it, its code goes to `impl Trait for Type`, and the trait is imported where the method is called. From
  `impl Trait for Type` its body goes into the trait, for every implementor. It refuses and names the place when another
  implementor would lack something, or `dyn Trait` would no longer work.
- When `semadex rename` moves the file or folder of a module, its `mod` line, all paths and imports, the `super` paths
  in it and `include_str!` follow, `net/` goes along with `net.rs`, and what it could see only because of its place
  becomes `pub(crate)`. Where the new folder has no module yet, `mod shop;` and `src/shop.rs` are made, or `mod.rs` where
  the project does it so. The folder of a whole crate moves too: the paths in `Cargo.toml` files change. It refuses
  where the new parent is compiled under other conditions, or `#[macro_use]` or `#[path]` ties the module to its place.
- `run find '$a.unwrap()'` lists code by its shape, however it is laid out; `$a` stands for any expression or type.
  `run replace '$a.len() == 0' '$a.is_empty()'` shows what it would change, and with `--apply` writes it and reports
  new errors. Names mean what they mean in the project: `old::sum($a, $b)` leaves another `sum` alone. A file or
  folder after the pattern limits it, `--where a=Vec` keeps places where `$a` is of that type or a reference to it,
  and `--at FILE` settles a name that means several things. The code between the brackets of macros such as `assert!`, `select!` or your own is searched too, and so are files that
  this build leaves out, as long as the pattern has no names to look up.
- `run api-diff` tells what the files here break for those who use the library, compared with its last tag or a commit that
  you name: functions, fields, variants, traits and what they need, features, the version of Rust. `--fail-on breaking`
  makes it a check for CI. `run api-diff clap@4.0.32` compares with the version in `Cargo.lock` and tells where your code
  uses what changed; `--used` shows only that. It reads what rustdoc knows, so names that macros make or that come from
  another crate count, and takes as long as `cargo doc` for that crate.
- `run coverage` runs the tests and tells for each file which lines none of them ran; `run coverage --since main`
  looks only at the lines that changed, and runs only the tests that can get there. Files or folders limit it, and what follows `--` goes to `cargo test`, such
  as `-- -p some-crate`. Only your own crates are built again. It needs `rustup component add llvm-tools`.
- `run profile run -- ARGS` runs the program optimized and tells where its time goes: the lines and functions of the
  project with what they call, and all functions by their own time, with threads, inlined functions, time in the
  system and memory. `run profile test NAME`, `run profile bench NAME` and `run profile ./some-program` work too, and
  `--seconds 10` before them ends a program that doesn't end by itself. It is built apart, in
  `target/semadex-profile`. On Linux it needs `kernel.perf_event_paranoid` at 2 or less, and no other tool. On macOS
  it uses [samply](https://github.com/mstange/samply) (`cargo install --locked samply`) and tells neither memory nor
  the system's share.
- `run affected-tests` names the tests that can notice what changed since the last commit, or `--since main`, or that
  use the files you give or a line of one (`src/size.rs:52`), nearest first, with the `cargo test` command for each group
  and the way from the test to the change. Calls are followed through traits and macros, and through programs that a
  test starts. With `--run` it runs just those and tells what fails; what follows `--` goes to `cargo test`.
- `run dependencies` shows which packages of a workspace use which, how often and where first, and modules that need
  each other, by the shortest circle. For a file or folder it lists what that uses and what uses it. A module and one
  inside of it may use each other, and what only tests use makes no circle. Code of the bodies of `macro_rules!` counts
  only where the index can tell what a name means. `run dependencies --cycles` shows only the circles and fails if
  there are any, for CI.
- `run unused` lists functions, types, constants, macros and other items that nothing uses, and those only tests use.
  Public items of a library that can be published count as used; `--public` lists those as well. It says how many
  items it leaves out because a line with their name could not be followed. It also names dependencies in `Cargo.toml`
  that neither the code of their package nor a macro mentions. `run outdated` lists crates with a newer version.
- Workspaces that the main one leaves out, such as `fuzz/`, are indexed when they first matter: usages, renames,
  callers and implementations include them. One with more than 200 packages is indexed on the side. Until that is
  done, answers say that it is missing if it mentions the name, and a rename is refused.
- `debug start --at src/lib.rs:12 -- cargo test some_name` builds first and stops in the program itself, also at a
  panic. Values are shown as Rust writes them. It needs GDB 14 or newer, or `lldb-dap` of LLVM 18 or newer, which
  comes with Xcode's command line tools. There the system may ask for a password until `sudo DevToolsSecurity -enable`
  has allowed debugging. With GDB, programs that the debugged one starts are followed: a breakpoint in your program also
  stops there when a test runs it. With LLDB, and so on macOS, join them with `debug attach`. `debug eval` and
  the conditions of breakpoints take Rust expressions, with closures, `match`, `matches!`, `if let`, ranges, casts and
  `format!`: `debug eval 'jobs.iter().filter(|j| j.state == State::Idle && j.price() > 2.0).count()'`. Functions of the
  program are called in it. The common methods of numbers, text, options, results, collections and iterators work also
  where the program has no code for them, and a result that is too large for its type is an error. `debug attach PID --at src/lib.rs:12` joins a program that runs already, and `debug stop`
  lets it run on. On Linux that may need `kernel.yama.ptrace_scope=0` or root.
- Code for other platforms or features is covered by naming those builds in `Cargo.toml`. Then `check` compiles all of
  them, usages and definitions come from all of them, and a rename changes them together:

  ```toml
  [workspace.metadata.semadex]    # or package.metadata.semadex
  features = "all"                # or a list
  no-default-features = false
  target = "x86_64-unknown-linux-gnu"
  builds = [                      # besides the one above
    { target = "x86_64-pc-windows-gnu" },
    { features = "all" },
  ]
  ```

  Each build has an index of its own in `target`, which takes as long as the first one. For another platform,
  `rustup target add` is needed once for the project's toolchain and once with `--toolchain 1.101.0`; answers say
  which one is missing. Without `builds`, usages and renames name the places in code that is left out.

Known gaps:

- Refactorings other than a rename see one set of features and one platform. They are compiled for all `builds` before
  they are shown, and refused if one of them breaks.
- About one in ten refactorings is refused, mostly because of the borrow checker or because the result would run code
  another number of times or in another order. The refusal has the compiler's words or the reason.
- With `rust-project.json`, libraries and their build variables are as exact as that file is, and code that the other
  build tool generates has to be there. A library that doesn't compile is named. Write the file again when dependencies change.
- LLDB follows one program. To look into one that it starts, use `debug attach PID`, or start that program itself with
  the arguments it gets. GDB follows both.
- While debugging, only functions that are in the program can be called: a generic one only for types that the code uses
  it with, and one that nothing calls not at all. Those that take a value for themselves, such as `into_iter`, are refused.
- Projects that need a compiler newer than Rust 1.101.0 can't be indexed. Those on a nightly compiler can, as far as
  that version knows the unstable features they use. The plugin moves on with each release of Rust.

## Python

Any project, with or without a `pyproject.toml`. Python itself is needed for tasks only; questions and checks are answered
by one native program, built from [ty and Ruff](https://github.com/astral-sh/ruff).

- `check` calls something an error only if Python fails on that line whatever the values: a name, module or member
  that isn't there, a call with too few or too many arguments, code that doesn't parse, or something done with a value that can't
  do it, such as `fetch()["a"]` where the `await` is missing, `1 + "a"` or `raise Cart()`. A value that contradicts an annotation
  is a warning, because Python runs such code. In a project that uses no type checker, what follows only from types that
  nobody wrote down is an info, which `--severity info` shows. A rule that `[tool.ty.rules]` sets to `"error"` is an error.
- `check` includes Ruff, with the project's own rules. Without any, only those that find mistakes are on. `fixes`
  applies Ruff's fixes, adds missing imports, and `from __future__ import annotations` where a class is used in its own annotations.
- A name that doesn't exist comes with the one that was probably meant, and `fixes` changes it.
- Several projects in one repository, such as `libs/core` and `libs/openai`, know each other: usages, renames and subclasses go through all
  of them, and each keeps its own settings, environment and `tests` folder. LangChain's 2,693 files take 7 seconds and 0.7 GB.
- Very large projects are checked in parts, so that they fit into a small machine: Home Assistant's 22,000 files take 1.6 GB instead of 5.
  `SEMADEX_PYTHON_MB` sets what the engine may take; without it, that depends on the memory of the machine.
  Questions give back what they took once it is too much, and renaming a method that 2,228 places use takes 13 seconds on two cores.
- `refs` of a method that Python calls by itself finds `with cart:` for `__enter__`, `len(cart)` for `__len__`, `Cart()` for `__init__`,
  and the operators, and counts the places where the type is unknown.
- Fields are followed where no dot leads to them: `replace(self, size=1)`, `case Cart(size=1)`, and the keys of a `TypedDict`
  in `cart["size"]`, `cart.get("size")` and `{"size": 1}`. `refs`, `def` and `rename` know them all, and start from any.
- `refs` and `callers` of a method also list where it is called through a class above, and say so. `refs` of an attribute lists who sets it.
- Code for another system or Python version, and code after something that never returns, is read as well: `refs`, `callers`, `rename`,
  `def` and `complete` work there.
- What a function returns is known without annotations, also with `@cached_property`, `@cache` and `@contextmanager`.
- Values that Python can't read are errors: `re.compile("(")`, `int("1.5")`, `{[1]: 2}`.
- Mistakes in `pyproject.toml`, `ruff.toml` and `ty.toml` are found by `check` too: what can't be read, and rules, options and versions
  that don't exist.
- The environment of the project is found by itself: `.venv` and `venv`, and those that uv, Poetry, PDM, Pipenv, Hatch, Conda
  and pyenv keep elsewhere. Without installed packages, imports of what `pyproject.toml` or
  `requirements.txt` lists are warnings, and without an environment all imports of packages are.
- Questions work for installed packages and the standard library as well, and lead to their code rather than to stubs.
- Functions without annotations are understood by what they return, and the parameters of tests by the pytest fixture of that name:
  from the class, the module, `conftest.py`, `pytest_plugins`, or an installed plugin such as pytest-mock.
- Jupyter notebooks are read as one program, cell after cell. Errors, usages, renames, `fixes` and `format` work in them, with the
  lines of the `.ipynb` file, and leave outputs as they are. A name that only a later cell defines is a warning.
- `rename` changes every use, with the methods that override or are overridden, pytest fixtures, `getattr(x, "name")`,
  `patch("package.module.name")`, `__all__` and docstrings with their examples, also `Cart(size=1)` in text. In `.rst`, `.md` and `.txt` files of the project it changes Sphinx roles
  and directives, `:::` lines of mkdocs, full names, and code blocks, and names the lines that may mean something else; what a
  changelog says of old versions stays. It is refused where the new name is taken or would mean something else, and
  tells the places that it left alone because the type there is unknown. `rename OLD_PATH NEW_PATH` moves modules and packages with every import, relative ones too, and with
  names in strings and settings that lead to them. A move after which some module couldn't be imported any more, because of a
  circular import, is refused with the line that would fail.
- `fixes` on a name or a selection refactors: move functions, classes and variables to another module, change a signature with its
  overrides, constructors and calls, extract a function, variable, constant or parameter, inline, pull members up or push
  them down, extract a superclass or a protocol, turn a method into a function or a function into a method, invert a
  function that answers yes or no, put parameters into one object, turn a class into a dataclass, give a type a name, turn
  a method into a property or back, hide an attribute behind a property, and delete what nothing uses. Each does all of it, or refuses and names the place
  in the way. Where the type before a call is unknown, it tells which calls it left alone.
- `fixes` on a name that isn't there yet writes it where it belongs: a function, class, method, attribute, property, constant,
  field, enum member or parameter, in the file or class that the code names, with the parameters and types that all its uses show.
  On a class it writes the abstract members that are missing, or overrides an inherited method (`--name METHOD`), with its
  types and the imports they need.
- `fixes` also offers other ways to write a place that the project's rules don't ask for, such as f-strings, `with` for `open`,
  `pathlib` or comprehensions, and says when one may change what the code does.
- `run annotate` writes types to functions that have none, from what they return, their defaults and the calls to them. It writes only what is
  known for sure, in the form that the project's oldest Python reads, and lists what it left open. `--apply` writes it.
- `run package-api NAME` shows what an installed package or a module offers, with signatures and the first line of each
  description; `run package-api click Command` or `json dumps` shows one thing with all of its text.
- `run fix` mends what the project's Ruff can by itself, and tells what is left.
- `run install` makes `.venv` if there is no environment and installs what the project needs, with the groups and extras that its tests
  and development need, with the tool it uses. `run add`,
  `remove`, `update`, `packages`, `outdated`, `why NAME`, `audit` and `build` go to the same tool.
- `run unused` lists functions, classes, methods and variables that nothing uses, or only tests, files that nothing imports, and
  packages that are asked for and not imported, or the other way round. Public names of a project that others can install count as used
  unless you add `--public`. What decorators register, frameworks load by its place, and settings or templates name is left out.
- `run affected-tests` names the tests that can notice a change: of what git shows as changed, since a commit (`--since main`), or
  of a file or `FILE:LINE`. It follows calls, fixtures, `conftest.py`, overrides and what decorators register, and tells the tests that
  surely get there from those that may. `run test --affected` runs them,
  in a repository with several projects each with its own environment. In 214 tries on Flask and httpx no test that
  ran the function was missing.
- `run coverage` runs the tests and lists the lines that none of them ran. With a path or `--since main` it runs only the tests that
  can get there. Each project of the repository runs its own tests with its own environment. `run profile FILE.py`, `-m MODULE`, `test` or a command of the environment shows which functions and lines take
  the time, over all threads and processes. Both need nothing installed.
- `run find '$a == None'` lists code by its shape, however it is laid out. `$a` is one expression, statement or name, `$$$a` any
  number of arguments or statements, and the same name twice means the same code twice; `$_` may differ. Named arguments fit in any
  order. Names mean what they mean in Python: `json.loads($a)` finds `loads(x)` after `from json import loads`, and leaves another
  `json` alone. `--where a=str` keeps places where `$a` is of that class, and `--at FILE` settles a name that means several things.
- `run replace '$a == None' '$a is None'` shows what it would change, and with `--apply` writes it and reports new errors. Imports
  that the new code needs are added, and those at the top that nothing uses any more go. A place where a comment would be lost, a name is
  something else, or Python couldn't read the result, is named and left as it is.
- `run dependencies` shows which modules import which, how often and where first, and modules that need each other. For a file or
  folder it lists what that imports and what imports it.
- `run import-cycles` lists modules that need each other while they load, and which of them fail when they are imported first.
- `run test` uses pytest, unittest or `manage.py test`, and names the line in your code where each test failed. Folders that
  hold packages, such as `src`, are on the search path, so nothing has to be installed first.
- `verify` runs the type checker that the project is set up for: mypy, Pyright, basedpyright, Pyrefly or ty. Without one, it
  compiles every file. `run lint` runs the project's flake8, Pylint or Ruff.
- `imports` and `format` follow the settings of isort, Black and Ruff in `pyproject.toml`.
- Django, 2,943 files, on 2 cores: the first check of everything takes 9 seconds and 1 GB, of which 0.8 stay, and a repeated one about a second.
- `run api-diff` tells what the files here break for those who use the package, compared with its last tag or a commit that you
  name: names, parameters, types, superclasses, the Python version it needs. `--fail-on breaking` makes it a check for CI.
  `run api-diff click==8.2.0` compares with the installed version and tells where your code uses what changed. Only the text of
  the files is read, nothing of the package runs, so names that a program makes at run time are not compared.
- `debug start -- pytest -k total` stops where a test fails, or at `--at src/shop/cart.py:12`. It works for scripts, `python -m`,
  pytest, unittest, `manage.py`, `uv run`, servers that reload themselves, and what a shell script or Makefile starts, and follows worker
  processes and forks. Values are shown whole, such as `Cart(items=[Item(name='pen')])`. Steps go over library code, unless a
  breakpoint is in it. It is [debugpy](https://github.com/microsoft/debugpy), which comes with the plugin, for Python 3.10 and later.
- `debug attach PID` needs GDB or LLDB before Python 3.14, and later for a program whose main thread waits, and a system that lets one program look into another: on Linux
  `sysctl kernel.yama.ptrace_scope=0`.

## Reports and contributions

Both are welcome, from people and from agents: [report a bug](https://github.com/MohammadMD1383/semadex/issues/new?template=bug.md)
or read [CONTRIBUTING.md](CONTRIBUTING.md). The skill tells agents how, and to post nothing without their user's yes.

## Licence

Apache-2.0. The engines are forks of other projects or build on them, listed in
[engines/UPSTREAM.md](engines/UPSTREAM.md).
