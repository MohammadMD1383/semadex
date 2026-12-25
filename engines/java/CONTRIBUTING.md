# Contributing

Use the current stable Rust toolchain, as in CI. See [Architecture](docs/architecture.md).

```sh
cargo build --release          # target/release/java-analyzer
cargo test --workspace         # set JAVA_HOME for JDK-dependent tests
cargo xtask dist               # build and collect into dist/
cargo xtask codegen            # regenerate AST nodes after editing crates/syntax/ast.def
cargo xtask codegen --check    # verify that generated AST nodes are up to date
cargo bench -p syntax          # parsing and incremental reparsing benchmarks
cargo +nightly fuzz run parse  # fuzzing (cargo-fuzz; there is also a reparse target)
```

Run these commands to check real code. Set `JAVA_HOME` to a JDK with `javac` for the evaluations.

```sh
java-analyzer parse crates/syntax/test_data/ok   # syntax errors and parse timing
java-analyzer analysis-stats /path/to/project    # import and analyze a whole project
cargo run --release -p evals --bin ja-eval       # scenario suite and javac differential testing
```

Error-level diagnostics on code that compiles are false positives. When adding a diagnostic,
check the JDK sources for false positives and use the scenario suite and javac differential
tests for correctness. See the [evaluation guide](evals/README.md).
