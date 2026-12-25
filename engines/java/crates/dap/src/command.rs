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
    let name = Path::new(program).file_name().unwrap_or_default();
    let name = name.to_string_lossy().trim_end_matches(".exe").to_owned();
    // `./gradlew` is next to the caller, not to this program.
    let given = Path::new(program);
    let program = match given.components().count() > 1 && given.is_relative() {
        true => cwd.join(given),
        false => given.to_owned(),
    };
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
        let old = env.get(key).cloned().flatten().unwrap_or_default();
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

/// A shell script that passes `JAVA_OPTS` to Java.
fn starts_java(program: &Path, cwd: &Path, env: &HashMap<String, Option<String>>) -> bool {
    let found = match program.components().count() > 1 {
        true => Some(cwd.join(program)),
        false => env.get("PATH").cloned().flatten().and_then(|path| {
            let mut all = std::env::split_paths(&path).map(|dir| dir.join(program));
            all.find(|p| p.is_file())
        }),
    };
    let text = found
        .and_then(|p| std::fs::read(p).ok())
        .unwrap_or_default();
    text.starts_with(b"#!") && String::from_utf8_lossy(&text).contains("$JAVA_OPTS")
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
            line(&["java", "-jar", "a.jar"]).0,
            ["java", agent, "-jar", "a.jar"]
        );
        let (gradle, _) = line(&["./gradlew", "test"]);
        assert_eq!(
            (gradle[0].as_str(), gradle[1].as_str()),
            ("/p/./gradlew", "--init-script")
        );
        assert_eq!(gradle[3], "test");
        let (maven, _) = line(&["mvn", "test"]);
        assert_eq!(maven[1], format!("-Dmaven.surefire.debug={agent}"));
        let (_, env) = line(&["sh", "run.sh"]);
        assert_eq!(env[0].1, format!("-Xmx1g {agent}"));
    }
}
