use clap::{Args, CommandFactory, Parser, Subcommand};
use semadex::error::{Error, Result};
use semadex::{daemon, install, mcp, ops, render, setup, skill};
use serde_json::{Value, json};
use std::path::PathBuf;

/// An IDE for AI agents.
///
/// AT is file:line:name, file:line:column, or a symbol: Type, Type#member, pkg.Type, file#name.
///
/// Exit codes: 0 ok, 1 nothing found or problems found, 2 ambiguous, 3 usage, 4 no plugin for this, 5 file error,
/// 6 internal error, 7 no answer in time (--within).
#[derive(Parser)]
#[command(version, max_term_width = 100)]
struct Cli {
    /// Print JSON
    #[arg(long, global = true, conflicts_with = "yaml")]
    json: bool,
    /// Print YAML
    #[arg(long, global = true)]
    yaml: bool,
    /// Work on this folder instead of the current one
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    project: Option<PathBuf>,
    /// Longest list to print, 0 for no limit
    #[arg(long, global = true, default_value_t = ops::DEFAULT_LIMIT)]
    limit: usize,
    /// Seconds to wait at most, such as while an engine loads a large project; it goes on loading. A task that isn't done by then is stopped
    #[arg(long, global = true, value_name = "SECONDS")]
    within: Option<u64>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args)]
struct At {
    at: String,
}

#[derive(Args)]
struct Files {
    /// Files or folders
    paths: Vec<String>,
    /// Files changed in git
    #[arg(long)]
    changed: bool,
    /// Git revision that --changed compares with
    #[arg(long, default_value = "HEAD", value_name = "REV")]
    base: String,
    /// The whole project
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Declarations in a file, or in a type given by name
    ///
    /// Of a long one, what functions have inside is only counted; name the function, file#name,
    /// or pass --limit 0 to see it.
    Outline {
        path: String,
        /// Also those of the supertypes
        #[arg(long)]
        inherited: bool,
    },
    /// Find symbols by name
    #[command(alias = "find", alias = "symbol", alias = "symbols")]
    Search {
        query: String,
        /// class, interface, method, function, field, ...
        #[arg(long)]
        kind: Option<String>,
        /// Include libraries; without it they are searched only when the project has no match
        #[arg(long)]
        libraries: bool,
    },
    /// Where a symbol is defined
    #[command(alias = "definition", alias = "goto")]
    Def(At),
    /// Where the type of a symbol is defined
    #[command(alias = "type")]
    Typedef(At),
    /// Implementations and overrides
    #[command(alias = "impls", alias = "implementations", alias = "overrides")]
    Impl(At),
    /// Usages
    #[command(alias = "references", alias = "usages", alias = "uses")]
    Refs {
        at: String,
        /// Include the declaration
        #[arg(long)]
        declaration: bool,
    },
    /// Signature and documentation
    #[command(alias = "hover", alias = "info", alias = "docs")]
    Doc(At),
    /// Source code of a declaration
    #[command(alias = "source", alias = "show", alias = "code")]
    Body(At),
    /// Names valid at a place
    Complete {
        at: String,
        /// Complete this code as if typed on that line, e.g. "user.getName()."
        #[arg(long)]
        expr: Option<String>,
    },
    /// Parameters of the call at a place
    Signature(At),
    /// The code a macro makes at a place
    Expand(At),
    /// Who calls it
    Callers(At),
    /// What it calls
    Callees(At),
    /// Supertypes
    #[command(alias = "supertypes")]
    Supers(At),
    /// Subtypes
    #[command(alias = "subtypes")]
    Subs(At),
    /// Where a value comes from and where it goes, through assignments, parameters and returns
    #[command(alias = "dataflow")]
    Flow {
        at: String,
        /// Only where it comes from
        #[arg(long)]
        from: bool,
        /// Only where it goes
        #[arg(long)]
        to: bool,
    },
    /// Commits that changed a declaration, through renames and moves
    #[command(alias = "log")]
    History {
        at: String,
        /// What each of them changed in it
        #[arg(long)]
        patch: bool,
    },
    /// Errors and warnings; exits with 1 when there are errors
    #[command(alias = "diagnostics", alias = "errors", alias = "lint")]
    Check {
        #[command(flatten)]
        files: Files,
        /// Least severe kind to report: error, warning, info, hint
        #[arg(long, default_value = "warning")]
        severity: String,
        /// Exit with 1 from this severity up
        #[arg(long, default_value = "error", value_name = "SEVERITY")]
        fail_on: String,
    },
    /// Quick fixes and refactorings at a place or for a range
    #[command(alias = "fix", alias = "actions", alias = "refactor")]
    Fixes {
        /// A place, file:line, lines file:12-20, text on a line file:12:a + b, or
        /// file:12:5-14:20 up to and without the last column
        at: String,
        /// Take this one from the list
        #[arg(long)]
        pick: Option<u64>,
        /// What to call what it makes; the file to move to; or the new parameters: b, a, c: number = 0
        #[arg(long, requires = "pick")]
        name: Option<String>,
        /// Write the change instead of showing it
        #[arg(long, requires = "pick")]
        apply: bool,
    },
    /// The places in this project that a stack trace names, with their code
    ///
    /// Reads any language's trace, also one from another machine or of built JavaScript with a source map:
    /// npm test 2>&1 | semadex trace
    #[command(alias = "stacktrace")]
    Trace {
        /// File with the trace; without it, or for -, standard input
        file: Option<PathBuf>,
    },
    /// Rename a symbol everywhere, or move a file or folder and correct what names it
    Rename {
        /// A symbol, a position, or the path of a file or folder
        at: String,
        /// The new name; for a file or folder also a path, or a folder to move it into. A `.java` file that
        /// becomes a `.kt` file is turned into Kotlin
        to: String,
        /// Write the change instead of showing it
        #[arg(long)]
        apply: bool,
    },
    /// Format files. With --changed only the lines that changed, where the formatter can (Java, Kotlin)
    #[command(alias = "fmt")]
    Format {
        #[command(flatten)]
        files: Files,
        /// Write the change instead of showing it
        #[arg(long)]
        apply: bool,
    },
    /// Sort and clean imports
    Imports {
        #[command(flatten)]
        files: Files,
        /// Write the change instead of showing it
        #[arg(long)]
        apply: bool,
    },
    /// Tasks of this project: build, test, lint, verify, ...
    Tasks,
    /// Run a task; exits with 1 when it fails
    Run {
        /// As `tasks` lists them, which this does too without a name
        task: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Check with the project's real compiler, the same as `run verify`
    Verify,
    /// Run a program and stop in it: breakpoints, steps, values
    ///
    /// Every stop shows the place, the code, the variables and the calls. The program stays
    /// stopped until the next command. It also stops where an exception is not caught.
    #[command(subcommand)]
    Debug(Debug),
    /// Add and remove languages
    #[command(subcommand)]
    Plugin(Plugin),
    /// Connect semadex to an agent, or say which agents of this project have it
    ///
    /// Writes an entry for the MCP server into the agent's own configuration, and a skill that says
    /// when and how to use semadex, which stays up to date by itself: claude-code, codex, cursor,
    /// copilot, opencode, kilo, cline, antigravity, windsurf, aider-desk. Restart the agent afterwards.
    Setup {
        agents: Vec<String>,
        /// For all projects of this user instead of this project
        #[arg(long)]
        user: bool,
        /// Take the entry out again
        #[arg(long, requires = "agents")]
        remove: bool,
        /// Only the MCP server
        #[arg(long, conflicts_with = "remove")]
        no_skill: bool,
    },
    /// Print the skill that teaches an agent semadex, for the languages of this project
    ///
    /// `setup` writes it for the agents it knows. For another one, name its folder of skills.
    Skill {
        /// Write it into this folder, as semadex/SKILL.md and files beside it
        dir: Option<PathBuf>,
    },
    /// Plugins, running engines and their memory
    Status,
    /// Stop the background process of this project
    Stop,
    /// Serve the Model Context Protocol on stdin and stdout
    Mcp,
    #[command(hide = true)]
    Daemon { root: PathBuf, socket: PathBuf },
}

#[derive(Args)]
struct Wait {
    /// Seconds to wait for the next stop
    #[arg(long, default_value_t = 30)]
    timeout: u64,
}

#[derive(Subcommand)]
enum Debug {
    /// Run a command until it stops or ends
    Start {
        /// file:12 or a function, file:12 if n > 3, or file:12 log n, total to print values and go on
        #[arg(long)]
        at: Vec<String>,
        /// Also stop at exceptions that are caught
        #[arg(long)]
        throws: bool,
        #[command(flatten)]
        wait: Wait,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Debug a program that runs already; `debug stop` lets it go on
    Attach {
        /// Number of the process
        pid: u32,
        /// As for start
        #[arg(long)]
        at: Vec<String>,
        /// Also stop at exceptions that are caught
        #[arg(long)]
        throws: bool,
        #[command(flatten)]
        wait: Wait,
    },
    /// Go on to the next breakpoint
    Continue(Wait),
    /// Run this line
    Next(Wait),
    /// Go into the call on this line
    Into(Wait),
    /// Finish this function
    Out(Wait),
    /// Stop where the program is now
    Pause(Wait),
    /// Wait for the next stop of a program that is still running
    Wait(Wait),
    /// Where it is stopped, again or for another call of the stack
    Show {
        /// Number of the call in the stack
        #[arg(long)]
        frame: Option<u64>,
        /// All variables and calls, those of libraries too
        #[arg(long)]
        all: bool,
    },
    /// Value of an expression there; it can also change things
    Eval {
        expr: String,
        #[arg(long)]
        frame: Option<u64>,
    },
    /// Add breakpoints
    Break { at: Vec<String> },
    /// Remove these breakpoints, or all when none is named
    Clear { at: Vec<String> },
    /// End the program, or let it go if it was attached to
    Stop,
}

#[derive(Subcommand)]
enum Plugin {
    /// What is installed, and what else there is
    List,
    /// Install or update: jvm, js, php, go, rust, python; OWNER/REPO or OWNER/REPO@TAG for a release on GitHub;
    /// or the address or path of an archive or folder
    Install {
        #[arg(required = true)]
        sources: Vec<String>,
        /// Also when a plugin from elsewhere has the same id
        #[arg(long)]
        replace: bool,
    },
    /// Delete an installed plugin
    Remove { id: String },
}

impl Debug {
    fn json(self) -> Value {
        let go = |action: &str, w: Wait| json!({"action": action, "timeout": w.timeout});
        match self {
            Debug::Start { at, throws, wait, command } => json!({"action": "start", "at": at, "throws": throws, "timeout": wait.timeout, "command": command}),
            Debug::Attach { pid, at, throws, wait } => json!({"action": "start", "pid": pid, "at": at, "throws": throws, "timeout": wait.timeout}),
            Debug::Continue(w) => go("continue", w),
            Debug::Next(w) => go("next", w),
            Debug::Into(w) => go("into", w),
            Debug::Out(w) => go("out", w),
            Debug::Pause(w) => go("pause", w),
            Debug::Wait(w) => go("wait", w),
            Debug::Show { frame, all } => json!({"action": "show", "frame": frame, "all": all}),
            Debug::Eval { expr, frame } => json!({"action": "eval", "expr": expr, "frame": frame}),
            Debug::Break { at } => json!({"action": "break", "at": at}),
            Debug::Clear { at } => json!({"action": "clear", "at": at}),
            Debug::Stop => json!({"action": "stop"}),
        }
    }
}

impl Files {
    fn json(self) -> Value {
        json!({"paths": self.paths, "changed": self.changed, "base": self.base, "all": self.all})
    }
}

fn with(mut v: Value, more: Value) -> Value {
    for (k, x) in more.as_object().into_iter().flatten() {
        v[k] = x.clone();
    }
    v
}

fn trace(file: Option<PathBuf>) -> Result<String> {
    use std::io::{IsTerminal, Read};
    let mut bytes = Vec::new();
    match file.filter(|f| f.as_os_str() != "-") {
        Some(f) => bytes = std::fs::read(&f).map_err(|e| Error::io(f.display(), e))?,
        None if std::io::stdin().is_terminal() => return Err(Error::usage("name a file with the trace, or send it to standard input")),
        None => {
            std::io::stdin().read_to_end(&mut bytes).map_err(|e| Error::io("standard input", e))?;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn request(c: Cmd) -> Result<(&'static str, Value)> {
    let at = |a: At| json!({"at": a.at});
    Ok(match c {
        Cmd::Outline { path, inherited } => ("outline", json!({"path": path, "inherited": inherited})),
        Cmd::Search { query, kind, libraries } => ("search", json!({"query": query, "kind": kind, "libraries": libraries})),
        Cmd::Def(a) => ("def", at(a)),
        Cmd::Typedef(a) => ("typedef", at(a)),
        Cmd::Impl(a) => ("impl", at(a)),
        Cmd::Refs { at, declaration } => ("refs", json!({"at": at, "declaration": declaration})),
        Cmd::Doc(a) => ("doc", at(a)),
        Cmd::Body(a) => ("body", at(a)),
        Cmd::Complete { at, expr } => ("complete", json!({"at": at, "expr": expr})),
        Cmd::Signature(a) => ("signature", at(a)),
        Cmd::Expand(a) => ("expand", at(a)),
        Cmd::Callers(a) => ("callers", at(a)),
        Cmd::Callees(a) => ("callees", at(a)),
        Cmd::Supers(a) => ("supers", at(a)),
        Cmd::Subs(a) => ("subs", at(a)),
        Cmd::Check { files, severity, .. } => ("check", with(files.json(), json!({"severity": severity}))),
        Cmd::Fixes { at, pick, name, apply } => ("fixes", json!({"at": at, "pick": pick, "name": name, "apply": apply})),
        Cmd::Flow { at, from, to } => ("flow", json!({"at": at, "from": from, "to": to})),
        Cmd::History { at, patch } => ("history", json!({"at": at, "patch": patch})),
        Cmd::Trace { file } => ("trace", json!({"text": trace(file)?})),
        Cmd::Rename { at, to, apply } => ("rename", json!({"at": at, "to": to, "apply": apply})),
        Cmd::Format { files, apply } => ("format", with(files.json(), json!({"apply": apply}))),
        Cmd::Imports { files, apply } => ("imports", with(files.json(), json!({"apply": apply}))),
        Cmd::Tasks => ("tasks", json!({})),
        Cmd::Run { task: None, .. } => ("tasks", json!({})),
        Cmd::Run { task, args } => ("run", json!({"task": task, "args": args})),
        Cmd::Verify => ("run", json!({"task": "verify"})),
        Cmd::Debug(d) => ("debug", d.json()),
        Cmd::Status => ("status", json!({})),
        Cmd::Stop => ("stop", json!({})),
        Cmd::Mcp | Cmd::Daemon { .. } | Cmd::Plugin(_) | Cmd::Setup { .. } | Cmd::Skill { .. } => unreachable!("handled before"),
    })
}

fn print(s: &str) {
    use std::io::Write;
    // A closed pipe, as with `| head`, is no error.
    let _ = std::io::stdout().write_all(s.as_bytes());
}

fn run(cli: Cli, cwd: PathBuf) -> Result<i32> {
    let fail_on = match &cli.command {
        Cmd::Daemon { root, socket } => {
            // One starts after every upgrade and every change of plugins.
            let project = root.clone();
            std::thread::spawn(move || skill::refresh(&Cli::command(), &project));
            return daemon::serve(root.clone(), socket).map(|()| 0);
        }
        Cmd::Mcp => return mcp::serve(cwd).map(|()| 0),
        Cmd::Check { fail_on, .. } => Some(ops::severity_rank(fail_on)?),
        _ => None,
    };
    let show = |op: &str, v: &Value| {
        // Where it was asked for behind the name of a task.
        let as_task = v["format"].as_str().filter(|_| op == "run");
        print(&if cli.json || as_task == Some("json") {
            v.to_string() + "\n"
        } else if cli.yaml || as_task == Some("yaml") {
            render::yaml(v)
        } else {
            render::text(op, v)
        })
    };
    if let Cmd::Setup { agents, user, remove, no_skill } = &cli.command {
        show("setup", &setup::run(&Cli::command(), &daemon::root_for(&cwd)?, agents, *user, *remove, !no_skill)?);
        return Ok(0);
    }
    if let Cmd::Skill { dir } = &cli.command {
        let root = daemon::root_for(&cwd)?;
        let Some(dir) = dir else {
            show("skill", &skill::show(&Cli::command(), &root));
            return Ok(0);
        };
        let dir = cwd.join(dir);
        let state = match skill::write(&Cli::command(), &root, &dir)? {
            skill::State::Changed => "changed",
            skill::State::Current => "current",
            skill::State::Own => "own",
        };
        show("skill_written", &json!({"dir": dir.join("semadex"), "state": state}));
        return Ok(0);
    }
    if let Cmd::Plugin(p) = cli.command {
        let changes = !matches!(p, Plugin::List);
        match p {
            Plugin::List => show("plugins", &install::list()),
            Plugin::Install { sources, replace } => {
                for s in &sources {
                    show("installed", &install::install(s, replace, &cwd)?);
                }
            }
            Plugin::Remove { id } => show("removed", &install::remove(&id)?),
        }
        if changes {
            skill::refresh(&Cli::command(), &daemon::root_for(&cwd)?);
        }
        return Ok(0);
    }
    let (op, params) = request(cli.command)?;
    let params = with(params, json!({"cwd": cwd, "limit": cli.limit, "within": cli.within}));
    let v = daemon::call(&daemon::root_for(&cwd)?, op, &params)?;
    show(op, &v);
    let failed = match op {
        "check" => fail_on.is_some_and(|f| v["worst"].as_u64().is_some_and(|w| w as usize <= f)),
        "run" => v["ok"] != json!(true),
        "format" => v["refused"].is_array(),
        "debug" => v["exit"].as_i64().is_some_and(|c| c != 0),
        _ => false,
    };
    Ok(failed as i32)
}

/// What to call instead of something that is no command: a task such as `semadex unused`, or what another tool calls
/// differently.
fn meant(e: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let Some(ContextValue::String(given)) = e.get(ContextKind::InvalidSubcommand) else { return None };
    if e.kind() != ErrorKind::InvalidSubcommand {
        return None;
    }
    if semadex::plugin::discover().0.iter().any(|p| p.tasks.iter().any(|t| t.name == *given)) {
        return Some(format!("`{given}` is a task: semadex run {given}"));
    }
    let instead = match given.as_str() {
        "inline" | "extract" | "refactor" | "actions" | "code-actions" | "generate" | "change-signature" => "`semadex fixes AT` lists the refactorings of a place or range, and `--pick N --apply` does one",
        "move" | "mv" => "`semadex rename FILE NEW-PATH` moves a file or folder and corrects what names it",
        "grep" => "`semadex search NAME` finds symbols, `semadex run find 'PATTERN'` finds code of a shape",
        "undo" => "nothing is kept to undo a change; without `--apply` a change is only shown",
        "restart" => "`semadex stop` ends the background process, and the next command starts it again",
        _ => return None,
    };
    Some(format!("there is no command `{given}`: {instead}"))
}

fn main() {
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        match meant(&e) {
            Some(t) => eprintln!("{t}"),
            None => drop(e.print()),
        }
        std::process::exit(if e.use_stderr() { 3 } else { 0 })
    });
    let as_json = cli.json;
    let here = std::env::current_dir().map_err(|e| Error::io("current folder", e));
    let code = here
        .map(|h| cli.project.as_ref().map_or(h.clone(), |p| h.join(p)))
        .and_then(|p| semadex::platform::canonical(&p).map_err(|e| Error::io(p.display(), e)))
        .and_then(|cwd| run(cli, cwd))
        .unwrap_or_else(|e| {
            if as_json {
                eprintln!("{}", json!({"error": e.to_json()}));
            } else {
                eprintln!("{e}");
                e.candidates.iter().for_each(|c| eprintln!("  {c}"));
            }
            e.kind.exit_code()
        });
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use semadex::plugin;

    /// The words of a command line, with quotes as in a shell.
    fn words(line: &str) -> Vec<String> {
        let (mut out, mut quote) = (vec![String::new()], None);
        for c in line.chars() {
            match (quote, c) {
                (Some(q), c) if q == c => quote = None,
                (None, '\'' | '"') => quote = Some(c),
                (None, ' ') => out.push(String::new()),
                _ => out.last_mut().unwrap().push(c),
            }
        }
        assert!(quote.is_none(), "{line}");
        out
    }

    /// The commands in a text, between backticks.
    fn commands(text: &str) -> Vec<Vec<String>> {
        text.split('`').skip(1).step_by(2).filter(|c| c.starts_with("semadex ")).map(|c| words(&c.replace('\n', " "))).collect()
    }

    fn ours() -> Vec<plugin::Plugin> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let dirs = std::fs::read_dir(root).unwrap().flatten().map(|e| e.path());
        dirs.map(|d| plugin::parse(&std::fs::read_to_string(d.join("plugin.toml")).unwrap(), &d).unwrap()).collect()
    }

    #[test]
    fn the_advice_for_agents_names_commands_that_exist() {
        let main = skill::main_file(&Cli::command());
        let advice = main.split("## Commands").next().unwrap();
        let found = commands(advice);
        assert!(found.len() > 15, "{}", found.len());
        for p in &ours() {
            assert!(!p.notes.is_empty(), "{} has nothing to tell", p.id);
        }
        let notes = ours().into_iter().flat_map(|p| p.notes.iter().flat_map(|n| commands(n)).map(|c| (Some(p.clone()), c)).collect::<Vec<_>>());
        for (plugin, c) in found.into_iter().map(|c| (None, c)).chain(notes) {
            let cli = match Cli::try_parse_from(&c) {
                Ok(cli) => cli,
                // --version and --help are no commands.
                Err(e) if !e.use_stderr() => continue,
                Err(e) => panic!("{c:?}: {e}"),
            };
            if let (Some(p), Cmd::Run { task, .. }) = (plugin, cli.command) {
                let task = task.unwrap_or_default();
                assert!(task.contains(':') || p.tasks.iter().any(|t| t.name == task), "{} has no task `{task}`", p.id);
            }
        }
    }

    #[test]
    fn the_skill_keeps_to_the_format() {
        let main = skill::main_file(&Cli::command());
        assert!(!main.contains("{"), "something was not filled in");
        // Under 5,000 tokens, as the format recommends.
        assert!(main.len() < 14_000, "{} characters", main.len());
        let about = main.lines().find_map(|l| l.strip_prefix("description: ")).unwrap();
        assert!(about.len() <= 1024 && !about.contains(": "), "{}", about.len());
        for word in ours().iter().flat_map(|p| p.name.split(' ')).filter(|w| *w != "and") {
            assert!(about.contains(word), "the description leaves out {word}");
        }
        // Whatever is new gets in by itself, if it says what it does.
        for c in Cli::command().get_subcommands().filter(|c| !c.is_hide_set()) {
            assert!(c.get_about().is_some(), "{} has no description", c.get_name());
        }
        assert!(main.contains("- `refs AT`: ") && main.contains("- `debug start -- COMMAND..`: "));
    }
}
