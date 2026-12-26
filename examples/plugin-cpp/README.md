# C and C++ for semadex

A plugin for [semadex](https://github.com/MohammadMD1383/semadex) that brings [clangd](https://clangd.llvm.org) along.
It is also the example to copy for a plugin of your own: this folder is laid out as a repository.

```sh
semadex plugin install OWNER/REPOSITORY      # the repository this folder was copied to
```

The project has to say how its files are compiled. With CMake, `semadex run configure` writes `build/compile_commands.json`;
other build systems have ways to write `compile_commands.json` ([list](https://clangd.llvm.org/installation#project-setup)).
CMake and a compiler have to be installed. Nothing leaves the machine.

## Copy it

| File | What to change |
|---|---|
| `plugin.toml` | everything: [the reference](https://github.com/MohammadMD1383/semadex/blob/main/docs/plugins.md) explains each line |
| `package.sh` | how your language server gets into the archive; the names of the archives have to stay as they are |
| `test/shop`, `test/run.sh` | a small project in your language, and what semadex should answer about it |
| `.github/workflows/release.yml` | nothing, if the scripts keep their names |

1. Copy the folder to a new repository.
2. `./package.sh && test/run.sh` until every line says `ok`.
3. Push a tag: `git tag v0.1.0 && git push origin v0.1.0`. The workflow tests the plugin and publishes the archives.
4. `semadex plugin install you/your-repository`.
5. If it should be suggested to others, [add it to the list](https://github.com/MohammadMD1383/semadex/blob/main/docs/plugins.md#getting-listed).

The archives contain clangd, which is part of LLVM and under the Apache License 2.0 with LLVM exceptions.
