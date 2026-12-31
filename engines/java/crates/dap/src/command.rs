//! semadex: debugging what a command starts, such as `java -jar app.jar`, `./gradlew test` or
//! `mvn test`. The programs with the code to debug get told to connect to the debugger, and wait
//! for it. Each kind of command passes that on in its own way.

use std::{
    collections::HashMap,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Context;
use crossbeam_channel::Receiver;

use crate::launch::{ArgFile, JavaCommand};

/// The command, changed so that its programs connect to `address`.
pub fn prepare(
    words: &[String],
    cwd: &Path,
    env: &HashMap<String, Option<String>>,
    address: &str,
) -> anyhow::Result<JavaCommand> {
    let (program, args) = words.split_first().context("the command is empty")?;
    let agent = format!("-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address={address}");
    let name = command_stem(program);
    // `./gradlew` is next to the caller, not to this program.
    let given = Path::new(program);
    let program = resolve_program(given, cwd, env);
    let mut command = Command::new(program);
    command.current_dir(cwd);
    // Exactly the caller's environment.
    if !env.is_empty() {
        command.env_clear();
    }
    for (key, value) in env {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let mut also = |key: &str, more: &str| {
        let old = env_value(env, key).unwrap_or_default();
        command.env(key, format!("{old} {more}").trim_start());
    };
    let mut arg_file = None;
    match name.as_str() {
        "java" => {
            command.arg(&agent).args(args);
        }
        "gradle" | "gradlew" => {
            let file = init_script(&agent)?;
            command.arg("--init-script").arg(&file.path).args(args);
            arg_file = Some(file);
        }
        "mvn" | "mvnw" => {
            // Maven runs these goals in its own process, everything else in a new one.
            if args
                .iter()
                .any(|a| a.starts_with("exec:java") || a.contains(":java@"))
            {
                also("MAVEN_OPTS", &agent);
            }
            for property in [
                "maven.surefire.debug",
                "maven.failsafe.debug",
                "spring-boot.run.jvmArguments",
            ] {
                command.arg(format!("-D{property}={agent}"));
            }
            command.args(args);
        }
        // The start scripts that Gradle, Kotlin and many others write.
        _ if starts_java(given, cwd, env) => {
            also("JAVA_OPTS", &agent);
            command.args(args);
        }
        // Whatever Java programs it starts.
        _ => {
            also("JAVA_TOOL_OPTIONS", &agent);
            command.args(args);
        }
    }
    Ok(JavaCommand { command, arg_file })
}

fn command_stem(program: &str) -> String {
    let lower = Path::new(program)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat"] {
        if let Some(stem) = lower.strip_suffix(suffix) {
            return stem.to_owned();
        }
    }
    lower
}

fn env_value(env: &HashMap<String, Option<String>>, key: &str) -> Option<String> {
    if let Some(value) = env.get(key) {
        return value.clone();
    }
    if cfg!(windows) {
        if let Some((_, value)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            return value.clone();
        }
    }
    None
}

fn resolve_program(given: &Path, cwd: &Path, env: &HashMap<String, Option<String>>) -> PathBuf {
    let base = match given.components().count() > 1 && given.is_relative() {
        true => cwd.join(given),
        false => given.to_owned(),
    };
    #[cfg(windows)]
    {
        if base.components().count() > 1 {
            if base.is_file() || base.extension().is_some() {
                return base;
            }
            for ext in ["exe", "cmd", "bat"] {
                let candidate = base.with_extension(ext);
                if candidate.is_file() {
                    return candidate;
                }
            }
            return base;
        }
        if base.extension().is_none() {
            let path = env_value(env, "PATH").or_else(|| std::env::var("PATH").ok());
            let pathext = env_value(env, "PATHEXT")
                .or_else(|| std::env::var("PATHEXT").ok())
                .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
            let exts: Vec<&str> = pathext
                .split(';')
                .map(str::trim)
                .filter(|ext| !ext.is_empty())
                .collect();
            if let Some(path) = path {
                for dir in std::env::split_paths(&path) {
                    for ext in &exts {
                        let candidate =
                            dir.join(format!("{}{ext}", base.to_string_lossy()));
                        if candidate.is_file() {
                            return candidate;
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    let _ = env;
    base
}

/// A shell or batch script that passes `JAVA_OPTS` to Java.
fn starts_java(program: &Path, cwd: &Path, env: &HashMap<String, Option<String>>) -> bool {
    let found = match program.components().count() > 1 {
        true => {
            let direct = cwd.join(program);
            if direct.is_file() {
                Some(direct)
            } else if cfg!(windows) && direct.extension().is_none() {
                ["bat", "cmd"]
                    .into_iter()
                    .map(|ext| direct.with_extension(ext))
                    .find(|p| p.is_file())
            } else {
                None
            }
        }
        false => env_value(env, "PATH").and_then(|path| {
            std::env::split_paths(&path).find_map(|dir| {
                let direct = dir.join(program);
                if direct.is_file() {
                    return Some(direct);
                }
                if cfg!(windows) && program.extension().is_none() {
                    for ext in [".bat", ".cmd"] {
                        let candidate =
                            dir.join(format!("{}{ext}", program.to_string_lossy()));
                        if candidate.is_file() {
                            return Some(candidate);
                        }
                    }
                }
                None
            })
        }),
    };
    let Some(found) = found else {
        return false;
    };
    let Ok(text) = std::fs::read(&found) else {
        return false;
    };
    let lossy = String::from_utf8_lossy(&text);
    if text.starts_with(b"#!") && lossy.contains("$JAVA_OPTS") {
        return true;
    }
    let is_batch = found
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"));
    is_batch && lossy.contains("%JAVA_OPTS%")
}

/// Only tests and programs that Gradle starts are debugged, not Gradle itself. Tests run again even
/// if nothing changed, and one after the other.
fn init_script(agent: &str) -> anyhow::Result<ArgFile> {
    let text = format!(
        "allprojects {{
    tasks.withType(Test).configureEach {{
        jvmArgs('{agent}')
        maxParallelForks = 1
        outputs.upToDateWhen {{ false }}
        outputs.cacheIf {{ false }}
    }}
    tasks.withType(JavaExec).configureEach {{ jvmArgs('{agent}') }}
}}
"
    );
    let path = std::env::temp_dir().join(format!("semadex-debug-{}.gradle", std::process::id()));
    std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(ArgFile {
        path,
        class_path: String::new(),
    })
}

/// The programs that connect, one after the other.
pub fn connections(listener: TcpListener) -> anyhow::Result<Receiver<TcpStream>> {
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("dap-accept".to_owned())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                if tx.send(stream).is_err() {
                    break;
                }
            }
        })?;
    Ok(rx)
}

/// The outermost folder of a build, up to the checkout.
pub fn project_root(cwd: &Path) -> PathBuf {
    const MARKS: [&str; 5] = [
        "settings.gradle",
        "settings.gradle.kts",
        "build.gradle",
        "build.gradle.kts",
        "pom.xml",
    ];
    let checkout = cwd.ancestors().find(|d| d.join(".git").exists());
    let inside = |d: &&Path| checkout.is_none_or(|c| d.starts_with(c));
    let marked = |d: &&Path| MARKS.iter().any(|m| d.join(m).is_file());
    let found = cwd.ancestors().take_while(inside).filter(marked).last();
    found.unwrap_or(cwd).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(words: &[&str]) -> (Vec<String>, Vec<(String, String)>) {
        let words: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let env = HashMap::from([("JAVA_TOOL_OPTIONS".to_owned(), Some("-Xmx1g".to_owned()))]);
        let java = prepare(&words, Path::new("/p"), &env, "127.0.0.1:9").unwrap();
        let text = |s: &std::ffi::OsStr| s.to_string_lossy().into_owned();
        let all = std::iter::once(java.command.get_program()).chain(java.command.get_args());
        let env = java.command.get_envs();
        let env = env.map(|(k, v)| (text(k), v.map(text).unwrap_or_default()));
        (all.map(text).collect(), env.collect())
    }

    #[test]
    fn each_kind_of_command_gets_the_agent_its_own_way() {
        let agent = "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:9";
        assert_eq!(
            line(&["java", "-jar", "a.jar"]).0[1..],
            [agent, "-jar", "a.jar"]
        );
        assert_eq!(
            line(&["JAVA.EXE", "-jar", "a.jar"]).0,
            ["JAVA.EXE", agent, "-jar", "a.jar"]
        );
        let (gradle, _) = line(&["./gradlew", "test"]);
        assert_eq!(Path::new(&gradle[0]), Path::new("/p").join("./gradlew"));
        assert_eq!(gradle[1].as_str(), "--init-script");
        assert_eq!(gradle[3], "test");
        let (gradle_bat, _) = line(&["./gradlew.bat", "test"]);
        assert_eq!(gradle_bat[1].as_str(), "--init-script");
        let (maven, _) = line(&["mvn", "test"]);
        assert_eq!(maven[1], format!("-Dmaven.surefire.debug={agent}"));
        let (maven_cmd, _) = line(&["mvnw.cmd", "test"]);
        assert_eq!(maven_cmd[1], format!("-Dmaven.surefire.debug={agent}"));
        let (_, env) = line(&["sh", "run.sh"]);
        assert_eq!(env[0].1, format!("-Xmx1g {agent}"));
    }
}
