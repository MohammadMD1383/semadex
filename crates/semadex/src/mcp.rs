//! A Model Context Protocol server over stdin and stdout, on the same operations as the CLI.
//!
//! Few tools with short descriptions: every one of them costs the agent context in every turn.

use crate::error::Error;
use crate::{daemon, render, text as texts};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const AT: &str = "file:line:name, file:line:column, or a symbol: Type, Type#member, pkg.Type, file#name";
const RANGE: &str = "file:line, file:line:name, whole lines file:12-20, text on a line file:12:a + b, or file:12:5-14:20 up to and without the last column";

const INSTRUCTIONS: &str = "Compiler-grade code intelligence for this project. Prefer these tools over text search \
for symbols, usages and types, and call check after editing. Files are read from disk, so edit them any way you \
like. An ambiguous symbol returns candidates; repeat the call with one of them.";

struct Tool {
    name: &'static str,
    about: &'static str,
    schema: fn() -> Value,
    writes: bool,
}

fn schema(props: Value, required: &[&str]) -> Value {
    let mut p = props;
    p["project"] = json!({"type": "string", "description": "Folder of another project"});
    json!({"type": "object", "properties": p, "required": required})
}

fn text(about: &str) -> Value {
    json!({"type": "string", "description": about})
}

fn choice(options: &[&str]) -> Value {
    json!({"type": "string", "enum": options})
}

fn limit() -> Value {
    json!({"type": "integer", "minimum": 0, "description": "Default 50, 0 for all"})
}

fn paths() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": "Files or folders"})
}

fn flag(about: &str) -> Value {
    json!({"type": "boolean", "description": about})
}

const TOOLS: [Tool; 14] = [
    Tool {
        name: "outline",
        about: "Declarations in a file or type, with lines; file#function for its inside.",
        schema: || {
            schema(
                json!({"path": text("File, file#name or type; libraries too"), "inherited": flag("Add inherited ones")}),
                &["path"],
            )
        },
        writes: false,
    },
    Tool {
        name: "search",
        about: "Find symbols by full or partial name across the project.",
        schema: || schema(json!({"query": text("Name"), "kind": text("class, interface, method, function, field, ..."), "libraries": flag("Libraries too, even if the project has a match"), "limit": limit()}), &["query"]),
        writes: false,
    },
    Tool {
        name: "inspect",
        about: "One symbol: its doc and type (doc), source code (body), definition (def), type's definition (typedef), the parameters of the call at that place (signature), or the code a macro makes there (expand).",
        schema: || schema(json!({"at": text(AT), "what": choice(&["doc", "body", "def", "typedef", "signature", "expand"])}), &["at", "what"]),
        writes: false,
    },
    Tool {
        name: "related",
        about: "Code related to a symbol: usages (refs), callers, callees, implementations (impl), supertypes (supers), subtypes (subs), commits that changed it (history), where its value comes from and goes (flow).",
        schema: || schema(json!({"at": text(AT), "what": choice(&["refs", "callers", "callees", "impl", "supers", "subs", "history", "flow"]), "patch": flag("history with diffs"), "from": flag("flow: only where it comes from"), "to": flag("flow: only where it goes"), "limit": limit()}), &["at", "what"]),
        writes: false,
    },
    Tool {
        name: "complete",
        about: "Members and names valid at a place. With expr, completes that text as if typed on the given line, without touching the file: expr \"user.\" lists the members of user.",
        schema: || schema(json!({"at": text(AT), "expr": text("Code to complete, e.g. \"user.getName().\""), "limit": limit()}), &["at"]),
        writes: false,
    },
    Tool {
        name: "check",
        about: "Errors and warnings in files, in files changed since a git revision, or in the whole project.",
        schema: || {
            schema(
                json!({"paths": paths(), "changed": flag("Files changed in git"), "all": flag("The whole project"),
                    "base": text("Git revision for changed, default HEAD"),
                    "severity": choice(&["error", "warning", "info", "hint"]), "limit": limit()}),
                &[],
            )
        },
        writes: false,
    },
    Tool {
        name: "trace",
        about: "The places of a stack trace that are in this project, with their code. Any language.",
        schema: || schema(json!({"text": text("The trace"), "limit": limit()}), &["text"]),
        writes: false,
    },
    Tool {
        name: "fixes",
        about: "Quick fixes and refactorings (extract, inline) at a place or range. pick shows one as a diff, or writes it with apply.",
        schema: || schema(json!({"at": text(RANGE), "pick": {"type": "integer", "minimum": 1}, "name": text("New name, or path for a move, or parameters: b, a, c: number = 0"), "apply": flag("Write the change")}), &["at"]),
        writes: true,
    },
    Tool {
        name: "rename",
        about: "Rename a symbol everywhere, or move a file or folder with its imports (A.java to A.kt turns it into Kotlin). Returns a diff; apply writes it.",
        schema: || schema(json!({"at": text(AT), "to": text("New name or path"), "apply": flag("Write the change")}), &["at", "to"]),
        writes: true,
    },
    Tool {
        name: "format",
        about: "Format files, or sort and clean their imports. Returns a diff, or writes it with apply.",
        schema: || {
            schema(
                json!({"what": choice(&["format", "imports"]), "paths": paths(), "changed": flag("Files changed in git"),
                    "all": flag("The whole project"), "apply": flag("Write the change")}),
                &[],
            )
        },
        writes: true,
    },
    Tool {
        name: "tasks",
        about: "The project's build, test, lint and verify commands, by name.",
        schema: || schema(json!({}), &[]),
        writes: false,
    },
    Tool {
        name: "run",
        about: "Run one of the project's tasks and return its problems. verify runs the real compiler.",
        schema: || {
            schema(
                json!({"task": text("Task name"), "args": {"type": "array", "items": {"type": "string"}, "description": "Extra arguments"}, "within": {"type": "integer", "description": "Stop it after so many seconds"}}),
                &["task"],
            )
        },
        writes: true,
    },
    Tool {
        name: "debug",
        about: "Run a program and stop in it. start runs command to a breakpoint (at), uncaught exception or its end; then next, into, out, continue, eval expr, show another frame. Each stop shows code, variables, calls.",
        schema: || {
            let list = |about: &str| json!({"type": "array", "items": {"type": "string"}, "description": about});
            schema(
                json!({"action": choice(&["start", "continue", "next", "into", "out", "pause", "wait", "show", "eval", "break", "clear", "stop"]),
                    "command": list("Program and arguments, or browser, URL"), "pid": {"type": "integer", "description": "Or attach to it"}, "at": list("file:12 or a function, file:12 if n > 3, or file:12 log n, m to print"),
                    "expr": text("For eval"), "frame": {"type": "integer"}, "all": flag("Libraries too"),
                    "throws": flag("At caught exceptions too"), "timeout": {"type": "integer", "description": "Seconds, default 30"}}),
                &["action"],
            )
        },
        writes: true,
    },
    Tool {
        name: "status",
        about: "Plugins, running engines, their memory.",
        schema: || schema(json!({}), &[]),
        writes: false,
    },
];

/// The tools that stand for several commands, with those.
pub fn renamed() -> impl Iterator<Item = (&'static str, Vec<String>)> {
    TOOLS.iter().filter_map(|t| {
        let s = (t.schema)();
        let ops = s["properties"]["what"]["enum"].as_array()?;
        Some((t.name, ops.iter().filter_map(Value::as_str).map(|o| format!("`{o}`")).collect()))
    })
}

fn list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|t| {
            json!({"name": t.name, "description": t.about, "inputSchema": (t.schema)(),
                "annotations": {"readOnlyHint": !t.writes, "openWorldHint": false}})
        })
        .collect();
    json!({"tools": tools})
}

/// The value of a parameter in the type that the tool wants. Some clients write numbers, flags and lists as
/// text; what is of no use is refused, since a parameter that is passed over makes a tool do something else.
fn as_asked(name: &str, wanted: &Value, v: Value) -> crate::error::Result<Value> {
    let kind = wanted["type"].as_str().unwrap_or("");
    let read = |t: &str| serde_json::from_str::<Value>(t).unwrap_or_else(|_| json!(t));
    let v = match (kind, &v) {
        ("integer" | "boolean", Value::String(t)) => read(t),
        ("string", Value::Number(_)) => json!(v.to_string()),
        ("array", Value::String(t)) => match read(t) {
            list @ Value::Array(_) => list,
            _ if matches!(name, "args" | "command") => json!(texts::words(t)),
            _ => json!([t]),
        },
        _ => v,
    };
    let fits = match kind {
        "integer" => v.is_u64(),
        "boolean" => v.is_boolean(),
        "string" => v.is_string(),
        "array" => v.as_array().is_some_and(|l| l.iter().all(Value::is_string)),
        _ => true,
    };
    match (fits || v.is_null(), kind) {
        (true, _) => Ok(v),
        (_, "array") => Err(Error::usage(format!("`{name}` must be a list of strings"))),
        _ => Err(Error::usage(format!("`{name}` must be of type {kind}"))),
    }
}

fn call(home: &Path, params: &Value) -> Result<Value, String> {
    let name = params["name"].as_str().unwrap_or("");
    let tool = TOOLS.iter().find(|t| t.name == name).ok_or_else(|| format!("unknown tool `{name}`"))?;
    let mut args = params["arguments"].clone();
    if args.is_null() {
        args = json!({});
    }
    let run = || {
        let known = (tool.schema)();
        if let Some(k) = args.as_object().and_then(|a| a.keys().find(|k| known["properties"].get(k).is_none())) {
            let all: Vec<&str> = known["properties"].as_object().into_iter().flatten().map(|(k, _)| k.as_str()).collect();
            return Err(Error::usage(format!("`{name}` takes no `{k}`, only {}", all.join(", "))));
        }
        let mut args = args.clone();
        for (k, v) in args.as_object_mut().into_iter().flatten() {
            *v = as_asked(k, &known["properties"][k], v.take())?;
        }
        let project = args["project"].as_str().map_or(home.to_owned(), |p| home.join(p));
        let project = crate::platform::canonical(&project).map_err(|e| Error::io(project.display(), e))?;
        args["cwd"] = json!(project);
        // Only values of the tool's own list reach the daemon as an operation.
        let op = match known["properties"]["what"]["enum"].as_array() {
            None => name,
            Some(allowed) => match args["what"].as_str() {
                Some(w) if allowed.contains(&json!(w)) => w,
                None if name == "format" => "format",
                _ => {
                    return Err(Error::usage(format!("`what` must be one of {}", json!(allowed))));
                }
            },
        };
        // Clients give up after a minute or so without a word on why. Tasks and programs take
        // the time they need.
        let mut limited = args.clone();
        if !matches!(op, "run" | "debug") && args["apply"] != json!(true) {
            limited["within"] = json!(50);
        }
        let v = daemon::call(&daemon::root_for(&project)?, op, &limited)?;
        Ok(render::text(op, &v))
    };
    Ok(match run() {
        Ok(t) => json!({"content": [{"type": "text", "text": t.trim_end()}]}),
        Err(e) => {
            let mut t = e.message;
            for c in e.candidates {
                t += &format!("\n{c}");
            }
            // Nothing found is an answer, not a failure of the tool.
            json!({"content": [{"type": "text", "text": t}], "isError": e.kind != crate::error::Kind::NotFound})
        }
    })
}

/// Serves until the client closes stdin.
pub fn serve(home: PathBuf) -> crate::error::Result<()> {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let mut calls = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let write = {
            let out = out.clone();
            move |m: Value| {
                let mut o = out.lock().unwrap();
                let _ = writeln!(o, "{m}").and_then(|()| o.flush());
            }
        };
        let Ok(m) = serde_json::from_str::<Value>(&line) else {
            write(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "not JSON"}}));
            continue;
        };
        let Some(id) = m.get("id").cloned() else {
            continue;
        };
        let Some(method) = m["method"].as_str() else {
            continue;
        };
        let ok = |v: Value| json!({"jsonrpc": "2.0", "id": id, "result": v});
        match method {
            "initialize" => {
                let asked = m["params"]["protocolVersion"].as_str().unwrap_or("");
                let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
                write(ok(json!({"protocolVersion": version, "capabilities": {"tools": {}}, "instructions": INSTRUCTIONS,
                    "serverInfo": {"name": "semadex", "version": env!("CARGO_PKG_VERSION")}})));
            }
            "ping" => write(ok(json!({}))),
            "tools/list" => write(ok(list())),
            "tools/call" => {
                // On its own thread, so a long check doesn't hold up a quick question.
                let (home, params, id) = (home.clone(), m["params"].clone(), id.clone());
                calls.retain(|c: &std::thread::JoinHandle<()>| !c.is_finished());
                calls.push(std::thread::spawn(move || {
                    write(match call(&home, &params) {
                        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
                        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": e}}),
                    });
                }));
            }
            _ => write(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("no method `{method}`")}})),
        }
    }
    for c in calls {
        let _ = c.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parameter_written_as_text_is_understood_or_refused() {
        let tool = |n: &str| (TOOLS.iter().find(|t| t.name == n).unwrap().schema)()["properties"].clone();
        let (run, fixes, check) = (tool("run"), tool("fixes"), tool("check"));
        let ok = |p: &Value, k: &str, v: Value| as_asked(k, &p[k], v).unwrap();
        assert_eq!(ok(&run, "args", json!("a.py -k 'x or y'")), json!(["a.py", "-k", "x or y"]));
        assert_eq!(ok(&run, "args", json!("[\"a b\"]")), json!(["a b"]));
        assert_eq!(ok(&check, "paths", json!("my file.py")), json!(["my file.py"]));
        assert_eq!(ok(&fixes, "pick", json!("2")), json!(2));
        assert_eq!(ok(&fixes, "apply", json!("true")), json!(true));
        assert_eq!(ok(&fixes, "pick", Value::Null), Value::Null);
        for (k, v) in [("pick", json!("two")), ("pick", json!(-1)), ("apply", json!("maybe")), ("at", json!(["a"]))] {
            assert!(as_asked(k, &fixes[k], v).is_err(), "{k}");
        }
        assert!(as_asked("args", &run["args"], json!([1])).is_err());
    }

    #[test]
    fn the_tool_list_stays_small() {
        // About 4 characters a token: under 2,000 tokens in every conversation.
        // Annotations are for the client and don't reach the model.
        let n: usize = TOOLS.iter().map(|t| json!({"name": t.name, "description": t.about, "inputSchema": (t.schema)()}).to_string().len()).sum();
        println!("{n} characters");
        assert!(n < 8000, "{n} characters");
    }

    #[test]
    fn unknown_arguments_are_refused() {
        let r = call(Path::new("/"), &json!({"name": "outline", "arguments": {"file": "x"}})).unwrap();
        assert_eq!(r["isError"], json!(true));
        assert!(call(Path::new("/"), &json!({"name": "nope"})).is_err());
    }
}