# Contributing

Fixes and reports are welcome, from people and from agents.

**Agents:** ask your user before you open an issue or a pull request, and show them the text. Both are public and go out
under their name. Keep everything from their own project out: code, paths, names, logs and secrets. Say in the text that
an agent wrote it.

## Reporting

[Open an issue](https://github.com/MohammadMD1383/semadex/issues/new?template=bug.md) with the smallest example that
shows the problem. Look first whether there is one already. A false error is the most valuable report: agents try to
fix code that is right.

## Changing something

1. For more than a small fix, open an issue first, so that nobody does it twice.
2. Find the place. `crates/semadex` is the core: commands, MCP, edits, tasks. `engines/` has one engine per language,
   and `plugins/*/plugin.toml` says what each can do. [docs/plugins.md](docs/plugins.md) explains how they work together,
   also for a new language.
3. Build it:

   ```sh
   cargo build
   scripts/build-engines.sh js     # the engine you need: java, kotlin, js, php, go, rust or python
   ```

4. Add a test that fails without your change, and run the tests of what you touched:

   ```sh
   cargo test && cargo clippy --all-targets -- -D warnings     # the core
   (cd engines/js && cargo test)                                # an engine; the others are in .github/workflows
   ```

5. Open a pull request against `main`. Say what was wrong, what is different now, and what you tried.

Some rules that hold everywhere:

- No false errors. If something isn't certain, it is a warning or nothing.
- A refactoring keeps what the code does, or refuses and says why.
- It has to stay light: 2 cores and 4 GB of memory are enough.
- `engines/java` and `engines/kotlin` are forks. List what you change there in
  [engines/UPSTREAM.md](engines/UPSTREAM.md).
- When behaviour changes, so does what agents read: `notes` in `plugin.toml` and
  [skill.md](crates/semadex/src/skill.md). The rest of the skill is made from the code.

Contributions are under the licence of the part you change: Apache-2.0, or MIT for `engines/java`.
