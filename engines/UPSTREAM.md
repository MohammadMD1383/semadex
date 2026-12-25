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
(https://github.com/carthage-software/mago, MIT or Apache-2.0), 1.69.1 from crates.io.

Left out of the copies: editor extensions, websites, CI files and the Java fuzzing project.
Kept: everything needed to build and test, plus the Kotlin engine's Gradle export script.

Each folder is its own Cargo workspace, because the two use different versions of `salsa`
and share crate names.

## Changes made here

List every change to engine code here, so upstream fixes can still be merged.

- `java/crates/project-model/src/maven.rs`: only modules of the same git checkout count as siblings,
  so a second checkout or a worktree next door is not loaded.
- `java/crates/java-analyzer/src/handlers.rs`: `workspace/diagnostic` lists clean files and hints too,
  so that a file that was not checked can be told from one without problems.
- `php/phpantom.patch`: a way to check the whole project in one call, to tell mismatches with
  native types from those with docblocks, a cache for the calls of a long method, and a project's
  own function winning over one of an extension that is not part of PHP (`defer` of Swoole).
  Everything else is in `php/src`.
