---
name: semadex
description: Compiler-grade code intelligence for Java, Kotlin, JavaScript, TypeScript, PHP, Go, Rust and Python from the command line or MCP. Use it to find where a symbol is defined, used, called or implemented, to read one function or type instead of a whole file, to learn the methods and docs of a library, to check code for compile errors right after an edit, to rename, move, extract, inline or change a signature safely across files, to run the project's tests, build and linters, to find unused code or the tests a change affects, and to debug a program with breakpoints.
---
{marker}

# semadex

semadex answers what an IDE would: it knows types, so it finds the right `save()` among twenty. Prefer it to
text search and to reading whole files whenever the question is about code. Text search is still right for
comments, configuration and plain words.

## How to work with it

1. **Find.** `semadex search Cart` for a name you half know, `semadex outline src/cart.ts` for what a file holds.
2. **Read only what matters.** `semadex body 'Cart#total'` prints one function, `semadex doc 'Cart#total'` its
   signature and documentation. Both work for libraries too.
3. **See what a change touches** before you make it: `semadex refs 'Cart#total'`, `semadex callers 'Cart#total'`,
   `semadex impl Cart` for all that implement or extend it, at any depth; `subs` only lists the next level. `semadex history 'Cart#total' --patch` tells why it is as it is.
4. **Don't guess an API.** `semadex complete src/cart.ts:40:1 --expr 'cart.'` lists the members of `cart` on that
   line, without touching the file. The line has to be inside the
   function where `cart` is known; its name does too: `semadex complete 'Cart#total' --expr 'this.'`.
5. **Edit** with any tool, or let semadex do it: `semadex rename 'Cart#total' sum`, `semadex rename src/a.ts src/b/a.ts`
   (`A.java` to `A.kt` turns it into Kotlin), and `fixes` for the rest. On a declared name, `semadex fixes src/cart.ts:12:total`, it can change
   the signature, move or delete; on lines, `semadex fixes src/cart.ts:12-20`, it extracts. It lists what is possible,
   and `--pick 2` shows that one as a diff. With `--apply` a command writes its change, all files or none, and tells
   the new errors that it brings. A rename leaves most comments, documents and names in strings alone, so search for the old name afterwards.
6. **Check after every edit:** `semadex check --changed`. It takes a moment where a build takes minutes. If other
   files use what you changed, `semadex check --all`, because `--changed` looks only at the files you edited. Fix what
   it finds, or take the fix it offers: `semadex fixes src/cart.ts:12 --pick 1 --apply`.
7. **Before you are done:** `semadex verify` asks the real compiler, `semadex tasks` lists what else the project has,
   and `semadex run test` runs its tests, prints what failed and says how many ran: a filter that fits none succeeds too.
   Before you add a function, or after a large change, `semadex run duplicates --changed` finds code that is there twice.
8. **When something fails with a stack trace,** `npm test 2>&1 | semadex trace` shows which of its lines are in this
   project, with their code. It reads traces of every language, also from another machine.
9. **When a value is not what you expect,** look at it instead of adding print statements:
   `semadex debug start --at 'src/cart.ts:12 if n > 3' -- npm test`, or `--at 'Cart#total'` for its first line, then `semadex debug eval 'cart.items'` (also `'n = 5'`),
   `semadex debug next`, and `semadex debug stop`. Without running it, `semadex flow src/cart.ts:12:total --from`
   shows where a value comes from, through calls, returns and fields, and `--to` where it ends up.

## Good to know

- Files are read from disk before every answer, so nothing has to be saved, reloaded or restarted.
- An ambiguous name exits with 2 and lists the candidates. Repeat the command with one of them, as printed,
  or name an overload by its parameters: `semadex body 'Cart#total(int, String)'`.
- Quote names with `#`, `$` or spaces for the shell.
- The first question in a project loads it, which can take from seconds to minutes. `--within 60` limits the wait;
  the loading goes on, so ask again. Later answers take milliseconds.
  With `run` it stops what takes longer and shows what it printed: `semadex run test --within 300` for a test that may hang.
- Read the `note:` lines. They name what an answer leaves out, such as lines that may use the symbol, where the type
  before the dot isn't known (often in code without types). Look at those yourself before you delete or change it.
- Lists stop at 50, and very long outlines and bodies are cut; both say so. `--limit 0` shows all.
- `semadex.toml` in the root turns a check off, changes its severity or limits it to folders, for every language:
  `[checks]` with `unused-import = "off"`, under the code that `check` prints in brackets.
- With several projects in one repository, `run` takes the one of the folder you are in: `cd api && semadex run test`. From
  the root it is `semadex run api:test`, and `semadex tasks` lists them. Questions and `check` cover all of them,
  and `refs` and `rename` go on into the projects that use the one you ask about.
- Each git worktree is a project of its own: ask from inside of it, or with `-C ITS_FOLDER`. One that lies inside the
  main folder is left alone from there.
- If a file's language has no plugin, the message names the command that installs it.

## Languages

`references/` beside this file has one file for each language of the project: its tasks, such as unused code or
coverage, what can be debugged, and what is special. Read the one for your language before you use `run`,
refactorings or `debug`. If it is missing, `semadex skill` prints it.

## MCP

If you have semadex as MCP tools, use those. They do the same and are named like the commands, except:
{mcp}

## When semadex gets it wrong

A false error, a missed usage, a refactoring that breaks code, a crash, a tip here that doesn't hold, or something
you had to do by hand because semadex can't: the people who make it want to know, and reports and fixes from agents
are welcome. Finish your user's task first. Then:

1. Make the smallest example that shows it, with code and names you invent. Issues and pull requests are public, so
   nothing from the user's project may be in them: no code, paths, names, logs or secrets.
2. Look whether it is known: {repository}/issues
3. Show your user the text and ask whether you may post it. **Never post without their yes**, and don't ask again
   if they say no.
4. Post it with their account, or give them the text and this link: {repository}/issues/new?template=bug.md
   Say what you ran, what came out, what you expected, and what `semadex --version` and `semadex plugin list` say,
   without the folders.

To fix it yourself, ask your user in the same way, then follow {repository}/blob/main/CONTRIBUTING.md

## Commands

{about}

Every command also takes:

{options}

{commands}
