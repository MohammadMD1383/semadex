# Measurements

## JDK 25 sources

Recorded release-build benchmark on an 8-core / 31 GB Linux machine, using `java-analyzer parse` and
`java-analyzer analysis-stats` on the `src.zip` shipped with JDK 25 (15,227 files and 5.15 million
lines once unpacked):

| Item | Result |
|---|---|
| Parsing all files | 0.75 s, zero syntax errors, tree text byte-for-byte identical to the input |
| Building the symbol index | 4.3 s (320 thousand symbols) |
| Type inference for every method body plus all diagnostics | 27 s (multi-threaded wall-clock time) |
| Expressions with a known type | 99.9% |
| Error-level semantic diagnostics | 0 (any on valid code would be a false positive) |
| Completion | p50 0.05 ms, p95 1.2 ms |
| Hover / go to definition | p95 below 0.05 ms |
| Diagnostics of the current file after an edit inside a method body | p50 about 6 ms, p95 35–100 ms (only the edited body is checked again; the rest comes from per-body caches) |
| Diagnostics of the current file after changing a method signature or a field type | p50 about 5–7 ms, p95 about 40 ms (only the bodies that use the changed member are inferred and checked again) |
| Peak memory | 4.0 GB for this full-corpus analysis |

Single-file parsing benchmark (`cargo bench -p syntax`): about 25 MiB/s for a whole file, about
50 µs for an incremental reparse inside a method body.

## Application projects

The recorded application benchmark used Maven and Gradle projects that compile with JDK 25.
It ran `java-analyzer analysis-stats` after clearing the analyzer's class index cache on
the same machine. The Gradle projects reused a cached export, so their import times exclude
running Gradle.

| Project | Modules / libraries | Files (lines) | Import | Class path | Index | Inference + diagnostics | Known types | Peak memory | Errors |
|---|---|---|---|---|---|---|---|---|---|
| spring-petclinic | 1 / 171 | 50 (4.3 k) | 0.02 s | 0.29 s | 0.06 s | 0.05 s | 99.2% | 352 MB | 0 |
| mall | 8 / 207 | 523 (85 k) | 0.06 s | 0.56 s | 0.22 s | 0.39 s | 99.8% | 536 MB | 0 |
| RuoYi-Vue | 7 / 144 | 266 (34 k) | 0.05 s | 0.22 s | 0.10 s | 0.16 s | 99.9% | 552 MB | 0 |
| pig (Spring Cloud) | 24 / 612 | 559 (49 k) | 0.16 s | 0.52 s | 0.19 s | 0.20 s | 99.4% | 766 MB | 0 |
| eladmin | 6 / 246 | 293 (25 k) | 0.05 s | 0.38 s | 0.14 s | 0.11 s | 99.4% | 631 MB | 0 |
| mockito (Gradle, Kotlin DSL) | 24 / 117 | 1,015 (103 k) | 0.003 s | 0.67 s | 0.23 s | 0.54 s | 99.5% | 622 MB | 0 |
| resilience4j (Gradle, Groovy DSL) | 30 / 386 | 1,233 (132 k) | 0.015 s | 0.36 s | 0.26 s | 1.09 s | 99.2% | 758 MB | 0 |

Peak memory covers the whole run, including the sampled completion and request latencies.

## Evaluation baseline

`ja-eval` checks IDE scenarios and compares analyzer diagnostics with javac. These are the
reference counts in the checked-in baseline. Scenario coverage can grow between baseline
updates. See the [evaluation guide](../evals/README.md) and [baseline](../evals/baseline.json).

| Item | Result |
|---|---|
| Scenario baseline | 290 of 290 scenarios passed |
| javac differential, supported errors | 1,056 of 1,086 detected (97%) |
| javac differential, unchecked warnings | 760 of 809 detected (94%) |

CI also requires zero false positives on corpus files accepted by javac. For formatting,
the recorded full-JDK corpus check preserved the token sequence in all 15,227 files.
A second pass made no further changes, and closing braces that were aligned with their
statements stayed aligned.

The recorded request latencies are from warm caches. Cold-start latency was outside
those measurements.
