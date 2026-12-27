# Project model

## Workspace root

The root is the client's `rootUri` (or first workspace folder). If that is
inside a Gradle build, the build's root (the directory with
`settings.gradle(.kts)`) is used.

## Several builds under one folder

A workspace folder may be one Gradle build, hold several side by side (a
monorepo of services), or both. Its **builds** are:
- the folder itself, when it has a settings or build file;
- every directory below it with a `settings.gradle(.kts)` that no build
  before it (the folder first, then by path) includes — an included build
  belongs to the build including it;
- every directory with a build file alone (Gradle 8 runs it as a build of
  its own) that is in none of those builds;
- every directory with a `pom.xml` (and no Gradle settings or build file)
  that is in none of those builds and no module of a Maven build before it
  — a Maven build is its root project and the modules it lists (Where the
  model comes from);

never under a `src` directory (a test's fixture builds), `buildSrc` or an
excluded directory (Files). A folder holding none is one build, read by
convention. A folder whose model is given (`projectJson` for the primary
folder, or its own `.kotlin-analyzer/project.json`) is one build.

Each build gets its own model — given in its own
`.kotlin-analyzer/project.json`, exported by the server, else by convention —
and the workspace is all of them at once, as several workspace folders
are. A build's modules see only its own and its included builds' code. The
`diagnostics` and `analysis-stats` commands read a root the same way.

## Modules and source sets

A **module** is a Gradle project (`:payments:api`) or a Maven project (`payments-api`). Each module has **source
sets**; the ones that matter:

| source set | sees | seen by |
|---|---|---|
| `main` | its own main, main of modules it depends on, its classpath | everything in the module, dependent modules |
| `testFixtures` | main | test, dependents' tests that declare it |
| `test` (and other test-like: `integrationTest`, …) | main, testFixtures, test classpath | nothing else |

Each source set lists its **source directories**, including generated ones
(OpenAPI / protobuf / KSP / kapt output under `build/`). Generated directories
are resolved like any other — their declarations are seen — but a source
directory under its module's build directory is *generated*: nothing is
reported in it (diagnostics.md).

## Where the model comes from

1. **Gradle init script** (shipped in `editors/gradle/`): a task the user runs
   (or the server runs on request) writes `.kotlin-analyzer/project.json` in the
   root:
   ```json
   {
     "version": 1,
     "jdk": { "home": "/path/to/jdk", "release": 21 },
     "modules": [
       {
         "path": ":payments:api",
         "directory": "payments/api",
         "buildDirectory": "payments/api/build",
         "sourceSets": [
           {
             "name": "main",
             "kind": "main",
             "sourceDirectories": ["src/main/kotlin", "build/generated-sources/openapi"],
             "moduleDependencies": [{ "module": ":common", "sourceSet": "main" }],
             "libraries": [
               { "coordinates": "org.springframework:spring-core:6.2.1",
                 "jar": "/…/spring-core-6.2.1.jar",
                 "sourcesJar": "/…/spring-core-6.2.1-sources.jar" }
             ]
           }
         ]
       }
     ]
   }
   ```
   Paths are relative to the root unless absolute. `buildDirectory` is the
   module's `layout.buildDirectory` (`<directory>/build` when absent). Libraries carry exactly the
   versions the build resolves for that source set — never "the newest in the
   Gradle cache". A file dependency (`files("libs/x.jar")`, `gradleApi()`)
   is a library without `coordinates`.

   **Included builds** (`includeBuild(…)` in the settings, in
   `pluginManagement` too, and the builds those include) are exported with
   the root build: a module's `path` is its path in the build tree — the
   included build's name, then its project path (`:shared`, `:shared:lib`) —
   and a dependency the build substitutes with an included build's project
   (`implementation("demo:lib")` → `:shared:lib`) is a module dependency on
   it, not a library. Their sources are the workspace's own wherever they
   are, inside the root or beside it.

   **Scripts.** Each `*.main.kts` anywhere, and each other `*.kts` where no
   build says what is compiled, is a source set of its own: scripts see
   nothing of one another but what `@file:Import` names. Scripts of a tool
   (`*.gradle.kts`, `*.foo.kts`) aren't. Its libraries are the runner's
   (standard library, `kotlin-reflect`, `kotlin-main-kts`: an installed
   compiler's, else ones downloaded before) and, for a `*.main.kts`, those
   `@file:DependsOn` names: jars beside it, or coordinates looked up in the
   local Maven repository and Gradle's cache with what their POMs bring in
   (parents, BOMs, exclusions, the nearest version). Nothing is downloaded:
   what isn't there is in `unresolved`, and the classpath is `partial`. The
   workspace is read again when a script comes, goes, or names other
   libraries.

   The init script reads three kinds of module:
   - **JVM** — the `java` plugin's source sets (Java, Kotlin/JVM, Spring…);
     a dependency on a Kotlin Multiplatform module reaches its `commonMain`
     and `jvmMain`.
   - **Kotlin Multiplatform** — `kotlin.sourceSets` with `kind` from the
     compilations they're part of (only test compilations: `test`). A source
     set sees what it `dependsOn` (transitively), a test also the main code
     *every* one of its compilations tests (`commonTest` → `commonMain`,
     `jvmTest` → `jvmMain` and `commonMain`), and the projects it declares
     (`api`/`implementation`/`compileOnly`), as their same-named, `commonMain`
     and `main` source sets. Libraries: the classpath of a JVM or Android
     compilation the source set is part of (its own one first), so
     `commonMain` gets the JVM's. A source set built only for JavaScript, Wasm
     or Native gets the klibs of the first platform it is built for, and for
     Native what the installed Kotlin/Native has itself (`~/.konan`,
     `KONAN_DATA_DIR`): the standard library and the platform's (`posix`,
     `UIKit`). Without it the classpath is partial. A klib's declarations are
     its `default/linkdata/**/*.knm` files, which have the form of
     `.kotlin_builtins`; an installed one is a folder, others are zip files.
   - **Android** (AGP) — `android.sourceSets`. One debug variant stands for
     the module (`debug`, else the first `<flavours>Debug`): its source sets
     (`main`, the flavours', the build type's) see one another, tests
     (`test…`, `androidTest…`) see them, another flavour or build type sees
     `main` only. Libraries: the variant's compile classpaths (main, unit
     test, device test) with Android archives read as their classes JARs, and
     the SDK's `android.jar`.

   Each source set also says its `platform` — `jvm`, or `other` for code
   built only for JS, Wasm or Native: only JVM code (Android's, and common
   code built for the JVM too) sees the JDK. Without it the name decides
   (`jsMain`, `iosArm64Test`, `nativeMain`, `webMain` are `other`). A
   `classpath` the build only partly resolved (a library that couldn't be
   fetched, a toolchain that isn't installed) is `partial`: names that
   would come from it are never called missing. `unresolved` names those libraries
   (`group:artifact`) for the reader of a check. The JDK is read from
   its runtime image (`lib/modules`) for its own release, which its `ct.sym`
   doesn't have, and from `ct.sym` for an older one; JDK 8 has `rt.jar`.
   A source set for an older release than the one read sees only the classes
   and members which that release had (`-Xjdk-release`, `jdk_release.rs`). The release is the root project's toolchain's, else
   the one every JVM source set compiles against (below) when they agree;
   else the JDK the build runs on is read, and what it alone says (a
   deprecation) isn't reported.

   Each source set also says its `compilerOptions`, read from the Kotlin
   compile task(s) it's part of: `warningsAsErrors` (`allWarningsAsErrors`,
   `-Werror`), `suppressWarnings` (`-nowarn`), `warningLevels` by the
   compiler's warning name (`-Xsuppress-warning=NAME` is `disabled`,
   `-Xwarning-level=NAME:error|warning|disabled`), `optIn`,
   `languageVersion` (unset, the plugin's version: `2.3`), `apiVersion`
   (unset, the language version) and `jdkRelease` (the task's Java
   toolchain, or `-Xjdk-release`). A source set in several compilations
   (Kotlin Multiplatform) gets them merged: warnings are errors if any
   compilation says so; suppressed, opted into or of one level only if all
   agree; a version only if all have the same.

   A source set with an explicit `kind` and dependencies (all of these) sees
   only what it lists; the implicit "a test sees its module's `main` and
   test fixtures" applies to source sets named `main` and `testFixtures`.
   Artifacts that don't resolve (offline, a failed download) are left out
   and reported as a Gradle warning.
   When neither `projectJson` nor `.kotlin-analyzer/project.json` is given
   for a build, **the server runs the export itself**, build by build:
   the init script is bundled in the binary, runs in the background
   (`./gradlew` when the build has a wrapper, else `gradle`, on a JDK that
   Gradle version runs on: jdk.md) and writes the
   model to the cache (`$XDG_CACHE_HOME/kotlin-analyzer/projects/<root>-<hash>/project.json`),
   so nothing lands in the project besides Gradle's own `build/` output.
   The export runs with `--no-configuration-cache` and isolated projects off
   (its tasks read projects while they run). The status bar shows which
   build it runs when there are several (`ledger (2/3)`).
   The workspace loads by convention meanwhile and reloads when the export
   finishes. The export is redone when the build files changed since it
   was made — one added, removed or written differently — or the init
   script did (a newer one exports more: compiler options). Build files
   are the scripts (`*.gradle`, `*.gradle.kts`: build and settings
   scripts, scripts they apply, precompiled script plugins), version
   catalogs (`*.versions.toml`), `gradle.properties`,
   `gradle-wrapper.properties`, `local.properties` and everything in
   `buildSrc`; those of its included builds count, those of another build
   below it don't. A hash of their paths and contents and the script's
   hash are recorded next to the model (`project.stamp`) and compared — at
   startup, on reload and when the client reports a build file changed —
   off the main thread. Contents, not modification times: a module
   removed, or a file copied with its old time, changes the model; a
   `git checkout` there and back, or a file stamped in the future,
   doesn't. A precompiled script plugin in a source directory is a source
   too: a change to it is read like any other. A failed export is
   reported with `window/showMessage`. `gradleExport: false` turns this
   off.
2. **Fallback by convention** when the file is missing: every directory of
   the build (not inside another build below it) with a
   `build.gradle(.kts)` is a module; `src/<set>/kotlin` and `src/<set>/java`
   are source directories of source set `<set>`, and so for the builds the
   settings include (`includeBuild("…")` with a string literal) outside
   the root, named by their build-tree path (`:shared:lib`); no module dependencies are
   known, so every module sees every other module's main code; libraries are
   unknown (navigation into libraries is limited, diagnostics that need
   library completeness stay silent). Where a module's build file, or a plugin
   script of the build that it applies (`src/main/kotlin/a/b.gradle.kts` is
   `a.b`), names a source generator (KSP, kapt, protobuf, SQLDelight, Apollo,
   ANTLR, jOOQ, OpenAPI), `build/generated` is a source directory of its main
   code: missing, it makes unresolved names warnings. A source set is a test one when its
   name says so — `test…` (`testDebug`), `androidTest…`, `…Test`
   (`integrationTest`, `commonTest`, `androidUnitTest`) — and main code
   otherwise (`main`, Kotlin Multiplatform's `commonMain`/`jvmMain`/`iosMain`,
   Android's build types and flavours). Kotlin Multiplatform's common source
   sets (`common…`) see only common code, never the platform source sets
   built on them.
   A folder without any build is one source set of all its files, unless it has
   `src/<name>/kotlin`. Its classpath stays partial, but it gets a standard
   library: that of an installed `kotlinc` (`KOTLIN_HOME`, `PATH`), else the
   newest release in Gradle's or Maven's cache.

3. **Maven** (a build with a `pom.xml` and no Gradle settings or build
   file): read from the POMs; Maven is never run. Its **modules** are the
   root project and the ones its `<modules>` list — in a `<profile>` too —
   and theirs, transitively; each is named by its `artifactId`, with its
   build directory `target` (or `<build><directory>`). Source set `main`
   has `src/main/kotlin`, `src/main/java`, `<build><sourceDirectory>`, the
   `<sourceDirs>` of the kotlin-maven-plugin (of the plugin, or of an
   execution of goal `compile` or `kapt`) and the `<sources>` of the
   build-helper-maven-plugin's `add-source`; `test` has `src/test/kotlin`,
   `src/test/java`, `<build><testSourceDirectory>`, the kotlin-maven-plugin's
   `test-compile` and `test-kapt` `<sourceDirs>` and build-helper's
   `add-test-source` `<sources>`. A path may use `${project.basedir}`,
   `${basedir}`, `${project.build.directory}` and the `<properties>` of the
   POM and its parents; a path using anything else, or a directory that
   doesn't exist, is left out. A source directory under the build
   directory is generated (as under Gradle's `build/`). So is every folder in
   `generated-sources` and `generated-test-sources`, configured or not.

   A module has what its own POM declares and what its parents in the
   build declare — `groupId`, `<properties>`, `<dependencies>`, source
   directories — the nearer one winning a property. Its parent is the POM
   at `<parent><relativePath>` (`../pom.xml` when not given) when that one's
   `groupId:artifactId` is the `<parent>`'s. A `<dependency>` on another
   module of the build (by `groupId:artifactId`; `${project.groupId}` is
   the module's own) is a module dependency:

   | the dependency | seen by |
   |---|---|
   | scope `compile` (the default), `provided`, `system` | main (and so test) |
   | scope `test`, `runtime` | test only |
   | `<type>test-jar</type>` or `<classifier>tests</classifier>` | as its scope says — the module's test code, not its main code |

   A module's test sees its main. Dependencies on anything else are
   libraries.

   **Libraries come from Maven itself.** When no model is given, the
   server exports the build's model in the background, as for Gradle: it
   runs the build's `mvnw` (else `mvn` on the PATH; `JAVA_HOME` set to the
   JDK it found, jdk.md) in the build's root with `--batch-mode --quiet
   --fail-never` and three goals of the dependency (3.11.0) and help
   (3.5.1) plugins, named by version so the build's own plugin
   management doesn't pick an older one (3.9.0 writes each module's JSON
   tree over the last one's), in this order: `dependency:tree` writes
   each module's dependencies as Maven resolved them (versions,
   exclusions and scopes after mediation) as JSON, `help:evaluate` the
   local repository, and `dependency:go-offline` downloads every module's
   libraries (without building a module: another module of the build
   isn't needed there). The download is last because it also resolves the
   build's plugins, and a goal that fails in a module skips that module's
   later goals. All of it goes to the cache, nothing to the project. The model in the cache is the POMs' — modules, source
   directories, module dependencies — with each source set's libraries
   from the tree:

   | the tree's scope | on the classpath of |
   |---|---|
   | `compile`, `provided`, `system` | main and test |
   | `runtime`, `test` | test |

   A module of the build in the tree, at any depth, is a module dependency
   (as its scope and type say, above) rather than a library; the libraries
   under it are the module's too. A library is its jar in the local
   repository, with the `-sources.jar` beside it when there is one (Maven
   isn't asked for sources: it resolves them only for a built build). A
   source set missing a library's jar (offline, a failed download), or of
   a module Maven wrote no tree for, has a partial classpath. Without an
   export — Maven missing or failing, `mavenExport: false` — libraries are
   unknown, as by convention, and a failed export is shown with
   `window/showMessage`.

   The export is redone when the build files changed, with the stamp as
   for Gradle: the POMs of the build's modules and of their parents found
   on disk, and the `.mvn` directory's files (`maven.config`,
   `jvm.config`, `extensions.xml`, the wrapper's properties). A `pom.xml`
   changed on disk reads the workspace again at once and exports again.



`workspace/executeCommand` `kotlin-analyzer.reloadWorkspace` re-exports the
model if the build files changed and reads the workspace again: new files
appear, files gone from disk or from the model are dropped, and every file
is placed by the new model (source set, package directory) even where its
text didn't change. A load started while another runs supersedes it.
*(Later: watching the files and the model instead of a command.)*

## Settings

`initializationOptions`:
- `projectJson`: where the exported model is, when not at
  `.kotlin-analyzer/project.json` in the root;
- `gradleExport` (default `true`): let the server export the Gradle model
  when none is given;
- `mavenExport` (default `true`): let the server run Maven to export a
  Maven build's model (its libraries) when none is given;
- `sourcePaths`: extra source directories (each becomes its own module);
- `ignorePatterns`: gitignore-style patterns of files not to analyse;
- `diagnostics.disabled`: names of checks to turn off; `diagnostics.experimental`:
  run experimental checks.

## Files

`.kt`, `.kts` (Kotlin) and `.java` (Java, read-only analysis). Everything
under `build/`, `.gradle/`, `.git/`, `node_modules/`, `out/` is ignored unless
it is a listed source directory. Inside a source directory, a directory is
code whatever its name — a package `build`, `out` or `target` included —
except a module's build directory and the directories that never hold
sources: tools' own (`.git`, `.gradle`, `.idea`, `.kotlin`,
`.kotlin-analyzer`) and `node_modules`.
