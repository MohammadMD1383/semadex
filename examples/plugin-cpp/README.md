# Sample plugin for semadex: C and C++

**This is a sample, not the C and C++ support of semadex.** That one will come with semadex itself. The sample shows
how a language gets into semadex from a repository of its own, and stays small for that.

A plugin for [semadex](https://github.com/MohammadMD1383/semadex) that brings [clangd](https://clangd.llvm.org) along.
It is the example to copy for a plugin of your own: copy it, and publish it from a repository of yours.

```sh
semadex plugin install MohammadMD1383/semadex-plugin-cpp-sample
```

The project has to say how its files are compiled. With CMake, `semadex run configure` writes `build/compile_commands.json`;
other build systems have ways to write `compile_commands.json` ([list](https://clangd.llvm.org/installation#project-setup)).
CMake and a compiler have to be installed. Nothing leaves the machine.

## Copy it

| File | What to change |
|---|---|
| `plugin.toml` | everything, first the `id`: [the reference](https://github.com/MohammadMD1383/semadex/blob/main/docs/plugins.md) explains each line |
| `package.sh` | how your language server gets into the archive, and `cpp-sample`, which is the `id` |
| `test/shop`, `test/run.sh` | a small project in your language, and what semadex should answer about it |
| `.github/workflows/release.yml` | nothing, if the scripts keep their names |

1. Copy the files to a new repository.
2. `./package.sh && test/run.sh` until every line says `ok`.
3. Push a tag: `git tag v0.1.0 && git push origin v0.1.0`. The workflow tests the plugin and publishes the archives.
4. `semadex plugin install you/your-repository`.
5. If it should be suggested to others, [add it to the list](https://github.com/MohammadMD1383/semadex/blob/main/docs/plugins.md#getting-listed).

The archives contain clangd, which is part of LLVM and under the Apache License 2.0 with LLVM exceptions.
