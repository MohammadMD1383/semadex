# Where the engines come from

Both engines are forks. Their own licences and notices stay in their folders.

| Folder | Upstream | Licence | Forked at |
| --- | --- | --- | --- |
| `java/` | https://github.com/l0ng-ai/java-analyzer | MIT | `5c13d2be4b13834436bf31f2f65d7efb872cfc2a` (0.3.36) |
| `kotlin/` | https://github.com/bash-spbu/kotlin-analyzer | Apache-2.0 | `3d5adb9ea55bd2d27a1b1b3c05558a26f1c0c4ae` (1.3.0) |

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
