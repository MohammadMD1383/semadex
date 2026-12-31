# Where the engines come from

The Java and Kotlin engines are forks. Their own licences and notices stay in their folders.

| Folder | Upstream | Licence | Forked at |
| --- | --- | --- | --- |
| `java/` | https://github.com/l0ng-ai/java-analyzer | MIT | `5c13d2be4b13834436bf31f2f65d7efb872cfc2a` (0.3.36) |
| `kotlin/` | https://github.com/bash-spbu/kotlin-analyzer | Apache-2.0 | `3d5adb9ea55bd2d27a1b1b3c05558a26f1c0c4ae` (1.3.0) |

`php/` holds no copy. It is a small program around PHPantom
(https://github.com/PHPantom-dev/phpantom_lsp, MIT) at
`a443d94d5aaa5d30780b1caca818008edb16124d`, which `fetch.sh` downloads and patches. Its rules
for what PHP refuses come partly from Mago
(https://github.com/carthage-software/mago, MIT or Apache-2.0), 1.69.1 from crates.io. JavaScript in PHP files
is read by oxc (https://github.com/oxc-project/oxc, MIT), SQL by sqlparser
(https://github.com/apache/datafusion-sqlparser-rs, Apache-2.0), both from crates.io.

`go/` holds no copy either: gopls (https://go.dev/gopls, BSD-3-Clause, Copyright The Go Authors)
v0.25.0, which `build.sh` downloads and patches. See [go/README.md](go/README.md).
`go/debug` uses Delve (https://github.com/go-delve/delve, MIT) v1.28.0 as an unchanged library,
`go/nil` NilAway (https://github.com/uber-go/nilaway, Apache-2.0).

Left out of the copies: editor extensions, websites, CI files and the Java fuzzing project.
Kept: everything needed to build and test, plus the Kotlin engine's Gradle export script.

Each folder is its own Cargo workspace, because the two use different versions of `salsa`
and share crate names.

`js/` uses tsrs (https://github.com/oxc-project/tsrs, Apache-2.0) 7.1.0 from crates.io. Two of
its crates, `tsrs_project` and `tsrs_parser`, are changed copies in `js/vendor/`. With a new version,
copy those crates again and look for `semadex:` in the old ones.

## Changes made here

List every change to engine code here, so upstream fixes can still be merged.

- `java/crates/project-model/src/maven.rs`: only modules of the same git checkout count as siblings,
  so a second checkout or a worktree next door is not loaded.
- `java/crates/java-analyzer/src/handlers.rs`: `workspace/diagnostic` lists clean files and hints too,
  so that a file that was not checked can be told from one without problems.
- `js/vendor/tsrs_project/src/overlayfs.rs`, `snapshotfs.rs`: an open file keeps its place in the
  project's list, because what TypeScript makes of merged interfaces depends on the order.
  Only `\n` ends a line in the positions that go in and out, not a lone `\r`.
  Closed Flow files translated to TypeScript (marked with `/*__semadex_flow__*/` at EOF) are parsed
  as `ScriptKind::TSX`.
- `js/vendor/tsrs_project/src/configfileregistrybuilder.rs`: a config that another one extends learns
  of new files, too.
- `js/vendor/tsrs_project/src/snapshot.rs`, `session.rs`: what is known for auto imports is brought up
  to date when one is asked for, not with every file that is opened or changed.
- `js/vendor/tsrs_project/src/projectcollection.rs`: of several projects that have a file, the one
  whose config includes it wins, then the one with the nearest config, not the first by name.
  A project made up for files that no config includes (`tsconfig.semadex.json`) comes last
  (`is_only_imported`, also in `projectcollectionbuilder.rs`).
- `js/vendor/tsrs_parser/src/parser_2.rs`: `in` is an operator again in the body of a function that
  stands in the head of a `for` loop. TypeScript 7 itself has this bug.
- `php/phpantom.patch`: a way to check the whole project in one call, to tell mismatches with
  native types from those with docblocks, a cache for the calls of a long method, and a project's
  own function winning over one of an extension that is not part of PHP (`defer` of Swoole),
  and three refactorings: change signature, safe delete, override a method.
  What is extracted can be named, and "extract function" keeps what the code does: native types only
  where the source proves them (`extract_function/facts.rs`), a refusal where a value would get lost.
  The other extract and inline refactorings refuse too where a value might differ or a call be missed.
  `make_static.rs`, `introduce_parameter.rs` and, next to "pull up", `push_down.rs` and
  `move_member.rs` are ours. "Pull up" now says why it refuses, and refuses what `__CLASS__`, a static
  variable or a hidden constructor would change.
  `code_actions/create_from_use.rs` creates what is used and not declared. `indexing/watch.rs`: a change on
  disk to an open file counts as its save, so the open files that depend on it are checked again.
  `rename/namespace/names.rs` decides for each name of a file what it becomes in a move, for classes and
  folders alike, also where a class and a namespace share a name or only part of a namespace moves. A
  move that can't be made whole is an error, not a warning beside it.
  `forward_walk/includes.rs`: what an included file leaves behind is kept for the whole project, a file gets only
  the variables that it names, and a `require_once` of a file that has certainly run does nothing. For semadex
  (`Backend::serves_semadex`) a check doesn't wait for more typing, and nothing is computed ahead of time.
  Its closed files always sleep (`indexing/dormant.rs`, upstream's `sleep-workspace-files`). A file that wakes
  unchanged only gets its parse back, and whatever goes through all files (`Backend::indexed_uris`) sees sleeping
  ones too.
  A class named in a string (`ClassRefContext::InString`) is a usage of it, and a rename changes it.
  Members named for `method_exists` and Reflection are usages (`symbol_map/extraction/expressions/string_names.rs`), and a
  variable that is used by its name isn't renamed (`used_by_its_name` in `rename/prepare.rs`).
  `not_own_refusal` there refuses what the project doesn't declare, `overridden_declaration` starts at the member that the others
  override, and `semadex/note` tells the usages that nobody can be sure of. A namespace renamed at its line changes the files before
  its folder moves, and `composer.json` (`rename/namespace/mod.rs`). `declaring_class_of_kind` in `definition/member/mod.rs` keeps a
  constant and a method of the same letters apart. A closure's `use ($x)` is the outer variable (`declaring_variable_scope`).
  Refactoring checks keep same-named methods and properties distinct when inlining calls, decline untyped
  properties in readonly classes, and honor grouped function imports when shortening or creating a function.
  A rename also reaches methods called directly on an anonymous class, including calls in a different case.
  Built-in classes indexed through multiple embedded stub URIs are not conflicting project declarations.
  Time and memory have limits where a file could use any amount: how many statements the types inside one expression may
  read (`INFERENCE_STATEMENTS` in `type_engine/mod.rs`), how many array keys and written-out values a type keeps
  (`php_type/normalize.rs`), and how long a constant expression may be (`rhs_resolution/scalar_fold.rs`). An answer that hit one
  is unknown and not wrong. Long methods that many files call are inferred once for all of them (`inference_kept_for_all`),
  and a file is parsed once where several threads want it (`parser/parse_cache.rs`).
  `code_actions/new_interface.rs` writes an extracted interface with its imports and types; `code_actions/visibility.rs` finds
  who needs a member before it gets less visible. What PHP brings can be searched and read by name (`BuiltIn` in `semadex.rs`).
  A `self` in the types of a closure means the class around it (`written_in` in `php_type/transform.rs`). `yield from`
  gives what the inner generator gives. The checks of overriding methods and of `#[Override]` are off, because
  `php/src/overriding.rs` knows more.
  What is certain to fail got more careful: exceptions of a `try` that nothing declares (`forward_walk/throw_points.rs`, and the
  `catch` that seems out of reach is still read, `control_flow.rs`), guards that ask what is installed (`diagnostics/existence_guards.rs`,
  `newer_builtins.rs`), a member that only a subclass makes public, a type narrowed after the first look at it
  (`diagnostics/unknown_members/member_check.rs`), a variable given to a call whose callee isn't known
  (`unknown_callee_arguments` in `scope_collector`), `__get` below a class that isn't installed (`inheritance/member_types.rs`), the bytes
  of a string and offsets of objects (`forward_walk/array_assignment.rs`), `catch` with an interface. An ancestor's own method comes
  before the one of its trait, and `use T { a as b; }` finds what `T` has from another trait (`inheritance/traits.rs`).
  A promoted parameter and its property are one symbol for usages and renames from every place (`references/dispatch.rs`,
  `rename/prepare.rs`). An extracted function never gets the name of a keyword (`extract_function/naming.rs`), and a variable that
  holds a property of `__get` or with a hook is only inlined where it is read once (`inline_variable.rs`).
  A call through a parent class or an interface is a usage of the method that overrides (`above` in
  `references/member_scope.rs`), also where a check narrows a property first (`receivers.rs`) or the case differs
  (`members.rs`). Who calls a class is who makes it (`call_hierarchy.rs`). A closure or anonymous class has its own
  variables wherever it stands, as in `new X(fn () => …)` (`inner_expressions` in `forward_walk/closure_walk.rs`), `key()` and the
  like know what the head of a `for` does (`while_for.rs`), and what an unknown callback gives is unknown
  (`call_resolution/template_binding.rs`, `Fiber::suspend` in `stub_patches/classes.rs`). A changed signature keeps `&`, `...` and
  the type of what stays, and names the arguments whose order would change what the call does (`remove_parameter/signature.rs`).
  What fails whatever the values are is told (`diagnostics/operations.rs`): objects used as arrays, functions or numbers,
  text without a number in math, spreading, cloning or throwing what can't be, a method on what may be null; each is asked
  again with the written types only before it is an error (`diagnostics/collect.rs`). An `array|false` keeps its array where
  one of its elements differs (`cond_narrowing/assertions.rs`), an untyped parameter that a function changes says nothing
  about the value (`by_ref_builtins.rs`), `__get` isn't asked for a declared property (`inheritance/member_types.rs`), and
  text such as `'src/**'` opens no comment (`comment_position.rs`). A method of a trait is also known by the name that
  `use T { run as start; }` gives it (`references/labels.rs`, `named_arguments.rs`). Which properties without a type can
  hold an object is found in one pass over the class, not by walking its methods for each (`forward_walk/possible_objects.rs`).
  `($a ?? $b)->m()`, a ternary and `match` are a call on each of the values (`SubjectExpr::Either` in
  `type_engine/subject_expr.rs`, `symbol_map/extraction/subject_text.rs`), and a check of a static property holds for the
  calls after it (`resolver/chain_keys.rs`).
  Implementations of a method of a class that isn't abstract are what overrides it, not what it comes from
  (`definition/implementation.rs`).
  After a `composer.json` changed, the subtypes of files that were read before are kept (`indexing/scan.rs`). A search by name reads
  the project first, and looks through a package's members only if its class is named (`workspace_symbols.rs`). The outline has classes
  without a name (`document_symbols.rs`). Files ending in `.phtml`, `.inc`, `.module` and the like count (`backend/settings.rs`).
  Everything else is in `php/src`.
- `java/crates/java-analyzer/src/kotlin_stubs.rs`, `config.rs`, `global_state.rs`, `handlers.rs`: the option
  `kotlinStubs`, a folder of Java files that stand for the project's Kotlin files.
- `java/crates/java-analyzer/src/gaps.rs`, `java/crates/project-model/src/{lib,gradle,maven}.rs`: a class that isn't
  found is no error where classes are known to be missing: a build that couldn't be read, a
  dependency that couldn't be downloaded, sources not generated yet, a file outside the build.
  A file that the build excludes gets no errors, and a note says which these are.
- `java/crates/classfile/src/code.rs`, `java/crates/ide/src/library.rs`, `java/crates/java-analyzer/src/library_files.rs`:
  the stub of a JDK class seen through `ct.sym` leaves out `jdk/Profile+Annotation`, which isn't valid Java and cost
  the class its supertypes, and has a folder for each version of Java.
- `java/crates/ide/src/assists.rs`, `assists/refactor.rs`: "extract method" takes `return`s along where the code after them
  never runs, works in a `case`, a lambda and among comments, gives back what the next round of a loop
  needs, and says why code can't be extracted (`Refused`), as "extract variable" does. Members are generated from
  the class, not from the code of its methods.
- `kotlin/crates/ide/src/completion.rs`: nothing is offered after the dot of what isn't known, instead of every extension.
- `java/crates/classfile/src/jdk_sources.rs`, `java/crates/base-db/src/class_paths.rs`, `java/crates/hir-def/src/library_source.rs`:
  where the JDK has no `src.zip`, the source of a class that is asked about comes from OpenJDK's repository.
  `java-analyzer/src/library_files.rs`: stubs that the Kotlin engine wrote are library files too.
- `java/crates/ide-db/src/observed_style.rs`, `editorconfig.rs`: what no setting says about formatting and the order of
  imports, some files of the project decide. `java/crates/ide/src/formatting.rs`, `formatting/split.rs`: IntelliJ's
  settings that keep simple methods, blocks, lambdas, classes and several statements on one line, comments in the first
  column, and (our own name) `ij_java_keep_annotations_in_one_line`. `byte @Nullable [] b` keeps its space.
- `java/crates/project-model/src/gradle.rs`: a Gradle source set other than `main` and `test` is a module of its
  own, and the class path of its compile task counts too.
- `java/crates/classfile/src/{container,lib}.rs`, `java/crates/ide/src/library.rs`: where the class path has the
  JDK's `ct.sym`, which only holds signatures, bodies are decompiled from `lib/modules`. One method
  the two sides disagree about no longer costs the bodies of the whole class.
- `java/crates/java-analyzer/src/{handlers,proto,config,main,global_state}.rs`: `workspaceSymbol/resolve`, so that a
  search doesn't write the source of every library class it lists.
- `java/crates/java-analyzer/src/tools/`, `main.rs`, `global_state.rs`: the request `semadex/task`, questions about
  libraries ported from jdx (API diff, also for what mixins name, `since`, uses, samples, text, resources, name mappings, metadata of mods, data flow
  and more). For it: `pool_uses` and `flow.rs` in `java/crates/decompiler/src/`, line numbers in
  `java/crates/classfile/src/code.rs`, and `binary_jar` in `java/crates/project-model/src/sources.rs`.
- `java/crates/classfile/src/zip_file.rs`: archives are read in pieces of 64 KB.
- `java/crates/dap`, the debug adapter: runs a command (`command.rs`) and debugs each program that it
  starts, one after the other; Kotlin's inline functions lead to their files (`smap.rs`); whole values,
  names and expressions of Kotlin when the client is semadex (`agent.rs`); an exception that ends a
  test stops there.
- `kotlin/crates/ide/src/java_stubs.rs`, `kotlin/crates/kotlin-analyzer/src/server/java_stubs.rs`, `kotlin/crates/hir/src/lib.rs`: the request
  `semadex/javaStubs`, which writes Kotlin files down as Java declarations.
- `java/crates/ide/src/assists*`, `hierarchy_refactor.rs`: refactorings that broke the code are fixed or no longer
  offered, among them extracting from a `case`, a `super(…)` call or an anonymous class, fields for values that
  change, generic constructors and methods, and enums whose constants implement a method. What is extracted can
  get another name (`newName` in the data of the action; `assist_with_name` in `lib.rs`, `handlers.rs`).
  `ide-diagnostics/src/typeck.rs` tells which methods a class has to implement.
- `java/crates/ide/src/assists/inline_statements.rs`: inline multi-statement Java methods, using typed temporaries
  for arguments and results to preserve evaluation order and conversions. Unsupported call sites get a reason.
- `kotlin/crates/hir-ty/src/members/overrides.rs`: `Int` and the like are told by name, so overriding works
  across the modules of a multiplatform project.
- `kotlin/crates/hir-ty/src/infer/{expressions,flow,property_paths}.rs`: `this.x = value` smart-casts `x`.
- `kotlin/crates/hir-ty/src/infer/validation.rs`: a `val` whose name is a soft keyword may be assigned later.
- `kotlin/crates/hir-ty/src/deprecation.rs`: importing a function deprecated as an error is no error.
- `kotlin/crates/hir-def/src/def_map.rs`: functions of one name from several libraries are all overloads.
- `kotlin/crates/syntax/src/lib.rs`: a statement may start with `(name) infix`.
- `kotlin/crates/hir-ty/src/infer/{call,declarations,type_mismatches,type_operations}.rs`: the class a generic
  call gives is judged, and a call is an error when every overload surely rejects an argument.
- `kotlin/crates/hir-ty/src/infer/{call,implicit_calls}.rs`: calls of a companion's or object's `operator fun invoke`
  through a class or object name record an implicit `invoke` call at `(` or `{` for references, callers and rename.
- `kotlin/crates/ide/src/assists/`: refactorings, quick fixes and conversions, with
  `lib.rs` (`assists`, `resolve_assist`, `movable`, `relocated`), `references.rs` and
  `file_rename.rs` (a change can create files), `diagnostics/imports.rs` (`path as alias`) and
  `hir/src/lib.rs` (two more exports). `kotlin-analyzer/src/server/{code_actions,editing}.rs` offer them,
  and `vfs/src/lib.rs` has `FileId::from_index` for it.
- `kotlin/crates/ide/src/goto_definition.rs`: a `$name` in a string is a name like others.
- `kotlin/crates/ide/src/lib.rs` (`AnalysisHost::recover`), `kotlin-analyzer/src/server/mod.rs`: a query that
  Salsa cancelled in a cycle stayed cancelled for ever, with all that need it. The next request clears that.
- `kotlin/crates/hir-ty/src/{members,signature}.rs`: a class of a library in the type of a declaration from
  another source set is the one of the source set that asks, as the two can use different versions.
- `kotlin/crates/ide/src/diagnostics/{mod,imports}.rs`: `unresolved-reference` is on by default. An import is
  judged by what its package or class has, and what an unbuilt project may generate is a warning. For it many
  names had to be found that were not: `hir-def/src/{resolver,def_map}.rs` (star imports of enums, inherited
  members of objects, `INVISIBLE_` suppressions, partly known libraries), `hir-def/src/item_tree/lower_kotlin.rs`
  (`vararg val`), `hir-ty/src/{lower,members,signature}.rs` (Java statics and views of Kotlin classes, annotation
  values) and `hir-ty/src/infer/*.rs` (level order of calls, SAM receivers, casts, contracts, Gradle's `Action`).
- `kotlin/crates/classfile/src/{hidden,java,lib}.rs`, `hir-def/src/{library,library_tree_store}.rs`: a public class
  has the members of superclasses that aren't public (`StringBuilder.setLength`). `INDEX_REVISION` has to grow
  when the same archive gives other declarations.
- `kotlin/crates/hir-def/src/resolver.rs`: a class can extend one named with its package (`: a.b.Base()`).
- `kotlin/crates/hir-ty/src/infer/completion.rs`: `expression_type`, which doesn't lose the class around.
- `java/crates/ide/src/move_class.rs`, `java/crates/java-analyzer/src/handlers.rs`: a file can move and get another
  name at once, full names are corrected, and what a moved file makes with `new` is imported.
- `kotlin/crates/ide/src/file_rename.rs`, `kotlin/crates/kotlin-analyzer/src/server/mod.rs`: a moved Java file
  changes the Kotlin files that use it.
- `kotlin/crates/ide/src/references.rs`: calling a constructor counts as a use of its class.
- `kotlin/crates/hir-ty/src/overrides.rs`: a class that takes a member from two interfaces binds all that
  implement either, for renames and signatures.
- `java/crates/java-analyzer/src/{gaps,global_state}.rs`, `java/crates/project-model/src/lib.rs`,
  `kotlin/crates/project-model/src/{lib,project_json}.rs`, `kotlin/crates/kotlin-analyzer/src/server/mod.rs`,
  `kotlin/editors/gradle/kotlin-analyzer.init.gradle`: `semadex/note` names the libraries the build didn't find.
  Without the Android SDK the classpath of Android code counts as partly known.
- `java/crates/hir-ty/src/{infer.rs,infer/expr.rs}`, `java/crates/ide-diagnostics/src/{exceptions,flow,typeck}.rs`: every value of a
  `switch` expression is inferred for and judged against what the whole is for. A default constructor
  whose superclass throws is reported at its class, as javac does, no longer where it is called. What
  `this(…)` and `super(…)` are given can't use the instance, below Java 25 too. A lambda needs its
  locals to have a value. Protected members in `new Base<>(…) { }` are no error.
  Type variables and arrays are judged against primitives, and as arguments (`infer/expr.rs`, `variables_reject`); a
  call that gives nothing is no argument; `super()` may be private; `abstract` on a constructor or field;
  `@Override` beside a type variable (`ide-db/src/overrides.rs`, `never_the_same`).
- `kotlin/crates/hir-ty/src/rules.rs`, `rules/`, `kotlin/crates/ide/src/diagnostics/{mod,facts}.rs`: errors of the compiler
  that upstream doesn't report: visibility, declarations that conflict or can't be, overrides, supertypes,
  type arguments, `suspend` calls, construction, labels. In `infer/`: numbers, conditions, lambdas,
  `throw`, `catch` and `for` in `type_mismatches.rs`, operators a type doesn't have, an `if` or `when` that
  lacks an `else` (`validation.rs`), and private members of other classes that no longer hide an
  extension of their name (`call.rs`, `declarations.rs`). Also there: annotation arguments, values and objects that
  can't be called (a local that can't no longer hides a function of its name), what an operator is given, and
  literals that are no element of the collection wanted (`listOf(1)`), comparisons of what is never equal, `val`s that `++` and `+=` change, calls of local functions and
  function values, and more values whose type is certain (`type_operations.rs`), what superclass constructors, `this(…)`, `super(…)` and enum entries
  are given (`construct` in `call.rs`), elements of arrays, lists and maps that are assigned (`element_wanted`). `base-db/src/fixture.rs`: more of the small standard library.

- Tried on well-known projects, which compile and so must have no errors (the tests
  `what_well_known_projects_write_is_right` show each case):
  - `java/crates/hir-ty/src/{method_resolution,subtype,ty,members,infer}.rs`, `infer/expr.rs`: supertypes of raw
    types are raw, overloads with classes of missing libraries are unsure, generic arguments, method references
    and variable arguments pick the overload that javac does, captured variables have their bounds, and what
    has a supertype in a missing library is not judged. `hir-def/src/resolver.rs`: a missing import doesn't fall
    back to the package. `ide-diagnostics/src/exceptions.rs`: a guessed overload doesn't say what is thrown.
  - `java/crates/java-analyzer/src/gaps.rs`: a file that the build doesn't compile has only syntax errors, and
    methods newer than the JDK found are no errors where the build asks for a newer one.
  - `java/crates/project-model/src/{gradle,lib}.rs`: dependencies that Gradle couldn't download, the Android SDK.
  - `kotlin/crates/hir-ty/src/infer/`: guards of a `when`, `provideDelegate`, classes declared in functions, function
    types called with their receiver, protected members that give way to extensions, `x is A || x is B`,
    and names under a receiver that isn't known (`uncertain_names`). `members.rs`: accessors of Java records,
    bounds of bounds, an `expect` class seen as its `actual`. `T & Any` is a nullability of its own
    (`ty.rs`, `classfile`, `hir-def`). `rules/`: members of external classes.
  - `kotlin/crates/hir-def/src/{resolver,expect_actual}.rs`: Kotlin's own `List`, `String` and the like win over
    `import java.util.*`; of the source sets above, the nearest `expect` counts.
  - `kotlin/crates/project-model/src/{lib,convention}.rs`: without an export from Gradle a local standard library is used.
  - From Kafka, in `java/crates/hir-ty/src/`: the fields of an anonymous class before those of its superclass
    (`own_field_of_local_class`), lambdas whose result the target widens (`widen_to_target`), `collect(toList())` as
    an argument of an argument (`collects_wider`), overloads that differ only in classes of missing libraries
    (`members.rs`, `same_signature`).
  - More errors in `kotlin/crates/hir-ty/src/`: extensions called on what may be null (`infer/narrowing.rs`), what
    `first()` of a list gives (`infer/call.rs`, `is_same_further_up`), arguments that differ in their type arguments
    (`check_only_choice`), a text where a function goes (`infer/fit.rs`), private members that hide inherited ones
    (`declaration_checks.rs`).
  - From mockk, Exposed, http4k and kotest, in `kotlin/crates/`: `hir-ty/src/infer/`: `::topLevel`, values of a type parameter
    that is a function, classes that extend a function type (`members.rs`, `function_supertype`), local infix
    functions, parameters called on a receiver, context parameters, `var`s of an object literal, members imported
    from an object of a generic class, a class and functions imported under one name, instances out of reach
    (`is_out_of_reach`), `@LowPriorityInOverloadResolution`, and Gradle's `Action` lambdas that name their
    parameter. `opt_in.rs`: members reached through a subclass. `rules/uses.rs`: recursion only where one
    function has the name. `hir-def/src/resolver.rs`: a missing import keeps its name, supertypes are read outside
    their class, nested classes of what an object in a body extends, `Outer.Nested` further out.
    `syntax/src/{lib,ast/kotlin}.rs`: infix `get` and `set`, an object literal with several supertypes as an argument,
    `else if ready() ->` in a `when`.
    `project-model/src/generators.rs`: modules whose build writes sources, for a build that can't be asked;
    `convention.rs`: platform tests see `commonTest`. `ide/src/diagnostics/`: names that a missing library or an
    unbuilt source may have.
  - From the whole of kotest, in `kotlin/`: `a shouldBe beOf<Int>()` as the body of a function
    (`hir-ty/src/infer/reassociation.rs`), `finally` starts with what was known before its `try` and code that never runs keeps
    what is known (`expressions.rs`, `flow.rs`), contracts about the receiver of an extension (`contracts.rs`), extensions
    for other type arguments or bounds than the receiver's, and a parameter `(T) -> R` that gives way to a function (`call.rs`).
    `ide/src/diagnostics/imports.rs`: `import Side.values` of an enum, type names that a superclass that isn't found may
    have, `kotlin.internal`, and a missing member of the project's own class is an error in an import.
    `editors/gradle/kotlin-analyzer.init.gradle`: a source set built only for the JVM sees `jvmMain`.
- `java/crates/ide/src/named_refactorings.rs`, `change_signature/written.rs`: the refactorings that editors have
  dialogs for (change signature, parameter object, move, push down, pull up, extract superclass, invert boolean), and safe
  delete, take their input as one line of text. `java-analyzer/src/handlers.rs` offers them as code actions to semadex only.
  What applying them at random to real projects and compiling showed is corrected in `change_signature.rs`,
  `move_refactoring.rs`, `move_class.rs`, `hierarchy_refactor.rs`, `extract_superclass.rs` and `assists/invert_boolean.rs`:
  calls through method references, `super` calls of overrides, visibility after a move, Javadoc references, blank finals,
  imports of nested classes, abstract members that subclasses would lack. Three of upstream's own tests moved a method
  that others then could not see; their methods are `public` now.
- `java/crates/ide/src/lost_visibility.rs`: when semadex moves files, `java-analyzer/src/handlers.rs`
  (`will_rename_files`) refuses and names each use that the new package would hide, overrides of
  package-private methods too.
- `kotlin/crates/hir-ty/src/infer/type_operations.rs`: a chain of calls is judged once for each call. Each call
  asked twice about the one before, which took forever from about 30 calls on.
- `kotlin/crates/hir-ty/src/infer/`: more errors: the parts of `val (a, b) = …`, arguments of generic functions, a class
  where a function goes and the reverse, nullable results of `as?`. A property of function type is called when the
  function of its name doesn't take the arguments, and a class has no `this` in its superclass's arguments.
- `kotlin/crates/hir-ty/src/infer/call.rs` (`value_before_reference`): the bare name in `name::function` can be a value, so a
  rename and a search for usages see it.
- `java/crates/java-analyzer/src/handlers.rs` (`diagnostics_of_all`): the check of a whole project uses up to four threads.
- `kotlin/crates/syntax/src/lib.rs`: an arrow or `while` on a line of its own, and a comment between a class and
  its constructor, are parsed.
- `kotlin/crates/syntax/src/lib.rs`: declarations that follow a `}` on the same line are parsed.
- `kotlin/crates/project-model/src/{standard_library,convention,lib}.rs`: a folder of Kotlin files without a build is read
  as one source set, with the standard library of an installed `kotlinc` or the newest one Gradle or
  Maven downloaded; without any, `semadex/note` says so.
- `kotlin/crates/hir-ty/src/infer/`: the types of `x?.let { … }`, `list.map { … }`, `Pair(a, b)`, `a to b` and sums are
  known (`type_operations.rs`, `is_decided_by_arguments`; `judged.rs` keeps it quick), so wrong uses of them are errors.
  So are keys and values that a collection can't hold, `null` for one, and functions passed by name that don't fit.
  An infix call takes only `infix` functions.
- `kotlin/crates/hir-ty/src/{members,infer}/local_classes.rs`: `object : Base { … }` and classes in functions are checked
  for missing and wrong overrides.
- `kotlin/crates/hir-ty/src/members.rs`: `MutableList.iterator()` is a `MutableIterator`, and the members of the Java class
  behind a Kotlin collection are used only where Kotlin has none of the name.
- `kotlin/crates/hir-def/src/resolver.rs`: a class nested in an interface isn't in scope in what implements it.
- `kotlin/crates/hir-ty/src/infer/`: more errors: calls that two functions take equally well, arguments outside a type
  parameter's bound, `return` in a lambda with the wrong type, a Java setter given the wrong type, `f.invoke()` and
  `val (a, b) = …` on what may be null, members of a `this` that may be null, a `when` that needs an `else`, and
  a setter of a `val`. `a?.b[0]` isn't one: the index belongs to the safe call. A file with a top-level property that has its
  accessor on a line of its own was taken for a script, where names aren't judged (`declarations.rs`, `is_script`).
- `kotlin/crates/ide/src/diagnostics/`: a missing import is an error, as for the compiler, except where
  generated sources are missing.
- `kotlin/crates/ide/src/assists/{restructure,hierarchy}.rs`: invert a boolean, put parameters into a class, name a
  type, extract a superclass. A property that moves or goes takes its accessors on their own lines along.
- `kotlin/crates/ide/src/{references,goto_definition}.rs`: the name before `=` in a call is the parameter, not the function. A
  rename follows it into other files, reaches what `object : Base { … }` and classes in functions override
  (`InferenceResult::local_overrides`) and every platform's `actual`, and keeps an import that others of the name need.
- `java/crates/ide-diagnostics/src/{typeck,language_level}.rs`: Java 26 and 27. Their only change to the language is in the
  preview of primitive types in patterns (JEP 530): constants are dominated by their value (`exact_constant`), and nothing
  follows a pattern that matches all. Also there: an `Integer` is never a `byte`.
- `java/crates/ide-diagnostics/src/{mistakes,control,leaks,regexes}.rs` are new: about 40 inspections (issue 110), such as `remove(i)`
  in a counting loop, a pattern that `Pattern` throws on, `return` in `finally`, files that are never closed. `collections.rs`
  also looks at `StringBuilder`s and arrays, `ignored_results.rs` at files, paths, locks and collections. Lists, sets and maps of
  different classes can be equal (`suspicious_calls.rs`), and a class with unknown supertypes says nothing about recursion.
- `java/crates/hir-ty/src/method_resolution.rs`: when no overload takes `f(Map.of("a", 1))` as it stands, the one that fits by its
  classes is asked for its type (`classes_fit`), not the first one in the text.
- `kotlin/crates/ide/src/diagnostics/mistakes/` is new: 36 inspections (issue 110), the list is in `docs/spec/diagnostics.md`.
- `kotlin/crates/hir-ty/src/infer/call.rs`: `f(*all)` isn't a call of an overload without `vararg`.
  `members/overrides.rs`: what a superclass delegates (`: Connection by connection`) is implemented for its subclasses too.
- `kotlin/crates/hir/src/lib.rs`: completion offers `Iterable<Int>.sum()` for a `List<Int>`, not the first `sum` there is.
  `kotlin/editors/gradle/kotlin-analyzer.init.gradle`: a build without repositories or offline says which libraries it lacks.
- `kotlin/crates/syntax/src/lib.rs`: a block below `val a = b` is a lambda of its own, not an argument of `b`.
- `java/crates/ide/src/assists.rs`: a generated constructor keeps the one without arguments when something calls it.
- `kotlin/crates/ide/src/assists/java.rs`, `server/code_actions.rs`: a client that says `experimental.changesJava` gets with a
  resolved refactoring what Java code needs (`data.java`), instead of a refusal; the core asks the Java engine for it at
  the stubs. Refactorings refuse a use that can be of another overload, an overload that is there already, and code
  that is private where it would go.
- `java/crates/ide/src/facade.rs`: `facade`, a refactoring that isn't offered: what uses a static member finds it in a class
  that another engine makes. `move_class.rs`: names written in full don't stop a move.
- `java/crates/ide/src/assists/invert_boolean.rs`: also record components, parameters of methods that override each other,
  what lambdas return, and `Boolean` that is never `null`. `rename.rs`: a written accessor goes with its component.
- `java/crates/ide/src/change_signature/{parameter_object,exceptions}.rs`: parameter objects for methods that override each
  other, lambdas, type variables, nested types and `...`; a new checked exception goes to the callers.
- `java/crates/ide/src/hierarchy_refactor.rs`: abstract methods and generic classes when pushing down, generic classes when pulling
  up; what a subclass couldn't see or the class still needs is refused. `move_refactoring.rs`: methods that call themselves,
  members of generic classes, generic destinations.
- `kotlin/crates/kotlin-analyzer/src/server/{included_formatter,formatting,settings}.rs`: Kotlin is formatted by the
  ktrs library as the project's build says; an external formatter only if the settings name one.
- `kotlin/crates/project-model/src/{scripts,local_repository}.rs`: each Kotlin script is a source set of its own with the
  libraries that `@file:DependsOn` names, as far as Maven or Gradle has them already. `hir-ty/src/infer/declarations.rs`:
  the statements of a script are inferred, and one that `kotlin` runs is judged like other code.
- `kotlin/crates/hir-ty/src/infer/call.rs`: a top-level property that is a function is called rather than a function of its
  name from further away (`val run = { n: Int -> n }`).
- `java/crates/dap/src/compiled_kotlin.rs`: in Kotlin code they take all of Kotlin. The text is written into a copy of the source
  file, in front of the statement that runs, and compiled with the compiler from Gradle's or Maven's cache.
- `java/crates/dap/src/breakpoints.rs`: a breakpoint in a class that isn't loaded yet doesn't move to a later line of the
  class around it.
- `java/crates/dap/src/{compiled,class_patch}.rs`: `evaluate` and conditions of breakpoints take all of Java. What the interpreter
  can't do (lambdas, method references, `switch`, `try`, classes) goes into a copy of the source as a nested class, `javac`
  compiles it, and the class is loaded into the program, with its uses of private members turned into `invokedynamic`.
- `java/crates/dap/src/running.rs`: `attach` takes the `pid` of a JVM and finds the port of its debug agent.
- `java/crates/project-model/src/lib.rs` (`module_folders`), `java-analyzer/src/kotlin_stubs.rs`: when the build can't be
  imported, the sources and Kotlin classes of its modules are found by their folders.
- `semadex/uses` (`uses.rs` in both `ide` crates, `server/uses.rs`, `handlers.rs`): for a list of files every name with
  the declaration of the project it means, and which members override what. The core finds unused code and affected
  tests with it.
- `semadex/shape` (`shape/` in both `ide` crates, `server/shape.rs`, `handlers.rs`): code with gaps such as `$a.size() == 0`, where
  files have code like it, and what they would be with other code there, for `run find` and `run replace`.
- Generated sources: the models (`gradle.rs` and its script, `maven.rs`, `kotlin-analyzer.init.gradle`, `project-model/src/lib.rs`) have
  the folders of annotation processors and of all Maven plugins, also before the build wrote them. A module that was compiled
  lacks nothing. `gaps.rs` and `say_what_is_not_checked` tell what is missing, and the first or last generated file of a folder that
  `didChangeWatchedFiles` names loads the project again.
- `kotlin/crates/syntax/src/lib.rs`: `(name) ?: …` and the like at the start of a statement or lambda is an expression.
- `kotlin/crates/hir-ty/src/infer/fit.rs`: a function that is overridden further down doesn't count for a functional
  interface.
- `kotlin/crates/ide/src/document_symbols.rs`: a property's range has its accessors on lines of their own.
- `kotlin/crates/classfile/src/jimage.rs` is new, `hir-def/src/library.rs` and `kotlin-analyzer/src/load.rs` use it: the JDK's own
  release is read from its runtime image, and Java 8 from `rt.jar`. `hir-def/src/jdk_release.rs` tells what an older release
  had, so a module for Java 11 doesn't see what came later (`def_map.rs`, `hir-ty/src/members.rs`).
- `java/crates/base-db/src/jdk_release.rs`, `ide-diagnostics/src/newer_api.rs`: classes and members of the JDK that came after the
  release that a module is for. `project-model/src/gradle.rs`: main and test code can be for different releases.
- `kotlin/crates/ide/src/diagnostics/explicit_api.rs` is new: explicit API mode, which the Gradle model tells
  (`kotlin-analyzer.init.gradle`, `project-model/src/lib.rs`). What refactorings add is `public` there (`assists/mod.rs`, `said_public`).
- `kotlin/crates/ide/src/assists/{members,extract,inline,convert}.rs`, `references.rs`: refactorings that left code which didn't compile
  (issue 241, and others that random refactorings of real projects found).
- `kotlin/crates/hir-ty/src/infer/call.rs` (`is_for_other_arguments`): an extension of `Option<Boolean>` isn't one of an `Option<T>`.
- `java/crates/syntax/src/algo.rs` (`token_at_offset`), `hir-def/src/signatures.rs` (`member_places`,
  `member_names`), `ide-diagnostics/src/typeck.rs` (`by_name`), `ide-db/src/search.rs` (`local_scope`): nothing walks over all members of a
  class for each of its members (issue 239). The same in `kotlin/crates/hir-def/src/item_tree.rs` (`companions`).
- `java/crates/ide/src/did_you_mean.rs`, `kotlin/crates/ide/src/near_names.rs` are new: an unknown name is told with the one that was
  probably meant, and a fix puts it there (issue 236).
- `java/crates/ide/src/{trial,type_migration,large_refactorings}.rs` are new: refactorings that change a declaration with all its uses
  (issue 111). `trial.rs` applies a change to a copy of the database and tells the errors that are new; `named_refactorings.rs` asks it
  before it hands out a change. An override gets the new result type in `change_signature.rs`.
- `java/crates/ide/src/to_kotlin/` is new: a Java file written in Kotlin (issue 112). `java-analyzer/src/handlers.rs` (`will_rename_files`)
  asks it for a file that moves to a name with `.kt`; `ide-diagnostics/src/nullness.rs` (`method_nullness`, `is_null_marked`) tells it
  what can be `null`.
- `java/crates/ide/src/out_of_sight.rs` is new, and `out_of_sight` in `kotlin/crates/ide/src/file_rename.rs`: a move between tests, main
  code and modules that takes a use out of sight is refused for clients that can still change their mind; the package line follows
  into another source root (issue 258).
- `java/crates/ide/src/did_you_mean.rs`: a class that only needs an import is told with its full name.
- `kotlin/crates/hir-ty/src/infer/{declarations,expressions}.rs`: a variable with a written type has that type after its first value, and
  a `val` without a value gets the type of its first one.
- `java/crates/hir-ty/src/infer.rs`: a class that never fits is told although its type arguments aren't known (`ArrayList<String> a =
  Collections.emptyList()`). `java/crates/project-model/src/maven.rs`: each execution of the compiler plugin has its own Java version.
- `kotlin/crates/ide/src/assists/inline.rs`: a variable isn't inlined where that changes the order of calls or repeats one.
- `kotlin/crates/hir-ty/src/infer/implicit_calls.rs` and `kotlin/crates/ide/src/implicit_uses.rs` are new: calls without the function's
  name (`a + b`, `a[0]`, `for`, `by`, `val (a, b)`, `this(…)`) are usages of it. It can't be renamed or deleted then, the definition
  of a sign is found, and a moved operator is imported. `references.rs` and `hierarchy.rs`: usages and callers of a method hold those of
  what it overrides and of what overrides it; a class has the callers of its constructors, a property those that read or change it.
- `java/crates/hir-def/src/visibility.rs`: classes of a folder that several modules compile are found in each of them.
- `java/crates/ide-diagnostics/src/lib.rs` (`import_out_of_reach`): imports of private classes and members, of those that only their
  package sees, and of a class by the name of a subclass. `java/crates/hir-ty/src/infer/expr.rs`: a type or a package that is used as a value.
- `java/crates/ide-db/src/search.rs`: `C::new` is a usage of the constructor. `ide/src/hierarchy.rs`: callers of a class with several constructors.
- `java/crates/ide-db/src/overrides.rs` (`likely`): a method whose parameters are of a library that wasn't found overrides one with the same
  types as they are written, for renames. `java/crates/ide/src/assists.rs`, `ide-completion/src/item.rs`: no imports of what can't be imported.
- `kotlin/crates/ide/src/references.rs`: a member with overrides in Java can be renamed, the Java engine changes the Java files; a refusal
  names the library's class. `kotlin/crates/project-model/src/lib.rs`: a build without the standard library gets the one of this machine.

- `java/crates/ide/src/change_signature.rs`, `java-analyzer/src/handlers.rs`: which Kotlin calls a changed Java signature changes, for the Kotlin
  engine. `kotlin/crates/ide/src/assists/signature.rs`, `java.rs`, `hierarchy.rs`: the Kotlin code follows it; lambdas of functional interfaces
  are changed too, and arguments stay computed in the same order. `hir-ty/src/infer/implicit_calls.rs`, `fit.rs`: which interface a lambda is of.
- `kotlin/crates/hir-ty/src/infer/declarations.rs`, `call.rs`, `expressions.rs`, `flow.rs`: the members of classes in a function and of
  anonymous objects. New `infer/builders.rs`: `buildList { add(x) }` has a type, from what the lambda gives to its receiver.
- New in `kotlin/crates/ide/src/`: `type_parameters.rs` (definition, usages and rename of `T`) and `labels.rs` (`this@Outer` and `return@f`
  belong to what they name). `goto_definition.rs`: `Alias()` names the type alias.
- New `kotlin/crates/kotlin-analyzer/src/server/notes.rs`, `ide/src/references.rs` (`unsure_uses`): the notification `semadex/note` tells the
  places that may be usages too, after a value whose type isn't known. A member of a class in a function isn't renamed then.
- `kotlin/editors/gradle/kotlin-analyzer.init.gradle`: a source set sees those it is associated or compiled with.
- `kotlin/crates/ide/src/assists/inline.rs`: the type parameters that an inlined function names are written as what they are for each call.
  `members.rs`: bounds of missing members are Kotlin's types, several of them are in a `where`. `intern/src/lib.rs`: a name has no backticks.
- `kotlin/crates/syntax/src/lib.rs` (`without_leading_parentheses`): `(name).member` and `(name)(1)` where a statement starts.
- `java/crates/hir-ty/src/infer/expr.rs` (`retarget_args`), `method_resolution.rs`: a lambda inside two generic calls takes its types from what
  is expected of the outer one. `ide/src/assists/refactor.rs`: a method whose body names its own type parameter isn't inlined.
- `java/crates/dap/src/assign.rs` (new), `evaluator.rs`, `fragment.rs`, `variables.rs`: `evaluate` in the context `repl` changes variables,
  fields and elements of arrays of the program: `=`, `+=` and the like, `++`, `--`. In other contexts it still refuses.
- `kotlin/crates/ide/src/completion.rs`, `hir-ty/src/infer/completion.rs`, `member_scope.rs`: completion knows what stands before the name after
  `::`, in types, in imports, after a value that captures or is smart cast, in assignments, and offers extensions of the class around and
  of imported objects. At most 2,000 entries instead of 200.
- `kotlin/crates/ide/src/assists/restructure.rs`: inverting a boolean changes its uses by a type of Java too.
- Kotlin libraries for JavaScript, Wasm and Native (`.klib`): `kotlin/crates/classfile/src/{kotlin,lib,class_file}.rs` read them from a zip
  file or a folder, `kotlin/editors/gradle/kotlin-analyzer.init.gradle` names them with the installed Kotlin/Native's own,
  `hir-def/src/{library,resolver}.rs` index them and have the default imports of these platforms, `hir-ty/src/members.rs`
  (`class_seen_from`, `sees_library_class`) tells the classes of common code apart from the ones of the platform.
- `kotlin/crates/syntax/src/lib.rs` (`without_supertype_annotations`): `class A : I, @Suppress("x") J`.
- `kotlin/crates/ide/src/assists/mod.rs` (`means_the_same`): nothing moves to a file where a name that it uses is something else.
- Bazel, Ant and Amper projects (issue 114): new `bazel.rs`, `ant.rs`, `amper.rs` (and `local_repo.rs` in Java) in both
  `java/crates/project-model/src/` and `kotlin/crates/project-model/src/`, wired into `lib.rs` (`ProjectKind`, `ModelOrigin`),
  `kotlin/crates/project-model/src/{builds,convention,local_repository}.rs`, `java/crates/java-analyzer/src/global_state.rs`,
  and `kotlin/crates/kotlin-analyzer/src/server/mod.rs`. Reads Bazel (`MODULE.bazel`, `WORKSPACE`, `BUILD(.bazel)`,
  `maven_install.json`, `bazel-bin`, `java_import`/`kt_jvm_import`), Ant/Ivy (`build.xml`, `build.properties`, `ivy.xml`),
  and Amper (`project.yaml`, `module.yaml`, `*.module-template.yaml`, `gradle/libs.versions.toml`, including multiplatform
  source sets), resolving dependencies from local Maven, Gradle, Ivy, Amper and Coursier caches and recording missing
  artifacts as unresolved so no false errors are reported.
- Native Windows x64 portability (issue 80): `java/crates/java-analyzer/src/kotlin_stubs.rs` and
  `kotlin/crates/kotlin-analyzer/src/server/java_stubs.rs` map absolute paths to relative stub folders preserving
  Windows drive letters and UNC shares identically on both sides; `java/crates/dap/src/{command,running,launch,compiled_kotlin}.rs`
  handle `.exe`/`.bat`/`.cmd` wrappers, `PATHEXT`, `%JAVA_OPTS%` batch scripts, `kotlinc.bat`, `jcmd.exe VM.command_line` +
  `tasklist` PID inspection, and `taskkill /T /F` process-tree cleanup; `kotlin/crates/project-model/src/launcher.rs` uses
  `gradle.bat` on Windows; `kotlin/crates/kotlin-analyzer/src/{dap.rs,server/mod.rs}` accept `.exe`/`.bat`/`.cmd` wrappers and
  normalize watched-file globs; `kotlin/crates/debugger/src/launch.rs` uses `taskkill /T /F` and `java.exe` fallback;
  `java/crates/{dap/tests/debug.rs,java-analyzer/tests/per_root_jdk.rs}` and `kotlin/crates/kotlin-analyzer/src/server/tests.rs`
  use portable home/stub paths.

## Not a fork: `js/`

Our own program around libraries from crates.io, pinned to exact versions in its `Cargo.toml`:

- [tsrs](https://github.com/oxc-project/tsrs) 7.1.0, Apache-2.0, a Rust port of TypeScript 7.1.2
  (Copyright Microsoft Corporation, Apache-2.0). TypeScript's `lib.*.d.ts` files are inside the
  program; tsrs's `NOTICE` lists their authors.
- [oxc](https://github.com/oxc-project/oxc) 0.164.0, MIT.
- `tsrs_lint` 7.1.0, from the tsrs repository, Apache-2.0: typescript-eslint's rules in Rust. Its
  rules run on the open program's own checker (`refactor/lint.rs`), without its engine.

tsrs keeps no stable Rust interface. The engine starts its language server
(`main.rs`), reads tsconfig files with it (`projects.rs`), and reads its syntax trees and types
for the refactorings (`refactor.rs` and `refactor/`). An update can touch these. Many accessors of
tsrs's nodes panic on a node of another kind, so check the kind first.

## Not a fork: `rust/`

Our own program that runs other programs. `rust/fetch.sh` downloads two of them at a fixed commit, and
`scripts/build-engines.sh rust` builds them:

- [Rust Intelligence](https://github.com/alex09x/rust-intelligence) (`ridx`), after 0.5.2, MIT or
  Apache-2.0, Copyright Alexander Panasenko. It answers navigation, completion and rename from an
  index that rustc writes, so it is tied to one version of the compiler.
  `ridx.patch` adds: `workspace/symbol` for `name#` lists every kind of item, exact names first, where it
  otherwise leaves functions out as soon as a type matches; `name#*` looks in libraries too. `derive(PartialEq)` leads to
  that trait and not to the compiler's own markers, and tuples, `()` and closures are `Clone` and `Copy`. A check that left a target without an index is
  not repeated until something changed. `ridx/definitions` answers for many places of a file at once. `ridx/structuralReplace` can list its matches, looks into the arguments
  of macros such as `assert!`, ignores trailing commas, writes names of the standard library so that they
  resolve, and settles more names by the context file. It is also adapted to the version of Rust in `rust/toolchain`;
  see below for how to move on.
- [rust-analyzer](https://github.com/rust-lang/rust-analyzer) 2026-12-21, MIT or Apache-2.0. It makes
  the refactorings. The one from rustup is not used: it fails in projects that pin a toolchain
  without that component.

Errors come from the project's own `cargo check`.

### Moving to a new release of Rust

Every six weeks. `.github/workflows/new-rust.yml` looks once a week, tries it, and opens an issue with the result.

1. See whether Rust Intelligence has moved already (`rust-toolchain.toml` in its repository). If so, take its newest
   commit in `rust/fetch.sh`, and drop from `ridx.patch` what it has now.
2. `scripts/move-rust.sh 1.102.0` writes the version to `rust/toolchain` and the README, builds everything and runs
   the tests. Everything else, the workflows included, reads that file.
3. Mostly it stops in `crates/ridx-driver`, because the compiler's own interfaces changed: 28 errors from 1.100 to
   1.101, all of them new names or types. The new ones are in the component `rustc-dev`, in
   `$(rustc +1.102.0 --print sysroot)/lib/rustlib/rustc-src/rust/compiler`. Correct them in a checkout of the pinned
   commit with `ridx.patch` applied, and write its `git diff` (after `git add -N .`) to `ridx.patch`.
4. Run the script again. The driver's tests compile items of every kind and compare what it wrote, so they find what
   changed its meaning and still compiles.
5. Try some real projects: `semadex check --all`, usages and renames in ripgrep and Tokio give what they gave before.

## Not a fork: `python/`

Our own program around [Ruff](https://github.com/astral-sh/ruff), whose repository also holds the type checker ty (1.5.0), at a
fixed commit, MIT, Copyright Astral Software Inc. `python/fetch.sh` downloads it and applies `ruff.patch`:

- `ruff_db/src/files.rs`: file notifications after a folder rename also synchronize ancestor directories,
  so imports resolve without restarting the server.
- `ty_server/src/extension.rs`: a program around the server can answer requests itself, with the server's databases. All of
  the project is checked, not only open files.
- `ty_python_semantic/src/types/certainty.rs`: how much is known about the object or function at a place, for telling
  what is certain to fail (`python/src/certain.rs`), and the classes of an object (`--where` in `python/src/shape.rs`).
- `ty_python_semantic/src/types/written.rs`: types as names that can be written into another file, for `python/src/annotation.rs`.
- `ty_python_semantic/src/types.rs` and `types/infer.rs`: a union that contains itself, such as a type for JSON, no longer takes
  exponential time, and gives up after 50 rounds. Without this, ty never finished on SQLAlchemy.
- `ty_python_semantic/src/types/definition_resolution.rs` and `bound_super.rs`: `super().name` leads to the member of the class that follows,
  so that usages and renames find it.
- `ty_python_semantic/src/lib.rs`: return types of functions without annotations are worked out by default. For that,
  `types/infer/builder/class.rs` keeps a class whose decorator returns something that is only partly known.
- `ty_python_semantic/src/types/dedicated/pytest/fixtures.rs` and `types/infer/builder/function.rs`: a parameter without an
  annotation has the type of the fixture that pytest passes, and plugins of installed packages are searched for fixtures.
- `ruff_db/src/notebook_file.rs` is new, and `ty_server/src/document/range.rs` uses it: positions in a notebook that no editor has
  open are those in the `.ipynb` file. `ty_server/src/session.rs` answers questions about such notebooks.
  It leaves telling of settings that can't be read to `src/settings.rs`.
- `ty_project/src/metadata/options.rs`: folders with packages can be named in `SEMADEX_SOURCE_ROOTS`.
- `ty_module_resolver/src/packages.rs` is new, and `resolve.rs` uses it: a repository can hold several projects, each with modules and
  installed packages of its own, which it sees before those of the others. `python/src/packages.rs` finds them.
- `ty_ide`: some functions are public, and a symbol tells where its name is. The search for references lets go of the trees of
  files in projects of more than 4,000, incoming calls can be looked for in some files only, and the fix `import httpx.URL` changes
  the use too, where it only adds `import httpx`.
- `ty_server`: `Session::forget` starts the projects with a new database, as nothing else gives back the memory. The extension says when.
- `ruff_workspace`: `required-version` is not checked, as it is about the project's own Ruff.

[Salsa](https://github.com/salsa-rs/salsa) 0.29.0, which ty keeps its results in, Apache-2.0 or MIT, is changed by `salsa.patch`:
what a result depends on is kept once and not again in each result above it, which saves sympy 60% of its memory.

The typeshed stubs in ty are Apache-2.0 and MIT. To move to another version, change the pin in `fetch.sh`, apply the patch by hand
in `ruff/`, and write it again with `git add -N . && git diff > ../ruff.patch`.

[debugpy](https://github.com/microsoft/debugpy) 1.8.23, MIT, Copyright Microsoft Corporation, comes with the plugin as published on
PyPI, including its Windows attach helpers. `src/debug.rs` talks to it, and `src/py/semadex_debug.py` puts it into each Python process.
