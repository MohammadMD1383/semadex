//! semadex: where a JVM that runs already waits for a debugger. It has to be started with the agent for
//! that, because the agent can't be loaded later.

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::Context;

/// Asks the JVM itself, when it chose the port. The JDK runs this from its source.
const LISTENER: &str = r#"import com.sun.tools.attach.VirtualMachine;

class Listener {
    public static void main(String[] args) throws Exception {
        VirtualMachine jvm = VirtualMachine.attach(args[0]);
        System.out.println(jvm.getAgentProperties().getProperty("sun.jdwp.listenerAddress", ""));
        jvm.detach();
    }
}
"#;

/// What the arguments of a JVM say about its debug agent.
#[derive(Debug, PartialEq)]
enum Agent {
    None,
    /// It connects to a debugger by itself.
    Calls,
    /// It starts to listen only when it is told to.
    Asleep,
    Listens(Option<(String, u16)>),
}

/// The host and port at which the JVM with this number listens.
pub fn listener(pid: u64, java: &Path) -> anyhow::Result<(String, u16)> {
    let args = arguments(pid, java).with_context(|| format!("There is no process {pid}"))?;
    match agent(&args) {
        Agent::Listens(Some(at)) => Ok(at),
        Agent::Listens(None) => ask(pid, java),
        Agent::Asleep => {
            let jcmd = java.with_file_name(if cfg!(windows) { "jcmd.exe" } else { "jcmd" });
            let mut command = Command::new(jcmd);
            command.args([&pid.to_string(), "VM.start_java_debugging"]);
            finish(command)?;
            ask(pid, java)
        }
        Agent::Calls => anyhow::bail!(
            "Process {pid} was started with `server=n`: it connected to a debugger by itself, and takes no other"
        ),
        Agent::None => anyhow::bail!(
            "Process {pid} was not started for debugging, and a JVM can't be prepared for it later. Start it with \
             `-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=localhost:5005`, or set this in \
             JAVA_TOOL_OPTIONS, and attach again; or start it with `debug start`"
        ),
    }
}

/// The command line of a process, and what its environment adds for a JVM.
#[cfg(not(windows))]
fn arguments(pid: u64, _java: &Path) -> Option<String> {
    if let Ok(line) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let mut all = String::from_utf8_lossy(&line).replace('\0', " ");
        let environment = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        for variable in String::from_utf8_lossy(&environment).split('\0') {
            let of_java = ["JAVA_TOOL_OPTIONS=", "_JAVA_OPTIONS=", "JDK_JAVA_OPTIONS="];
            if let Some(options) = of_java.iter().find_map(|name| variable.strip_prefix(name)) {
                all.push(' ');
                all.push_str(options);
            }
        }
        return Some(all);
    }
    // Systems without /proc: `E` adds the environment.
    let shown = Command::new("ps")
        .args(["-Eww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let all = String::from_utf8_lossy(&shown.stdout).into_owned();
    (!all.trim().is_empty()).then_some(all)
}

/// The command line of a process on Windows: asks `jcmd` for the JVM's arguments (including
/// `JAVA_TOOL_OPTIONS` / `_JAVA_OPTIONS` / `JDK_JAVA_OPTIONS`), falling back to `tasklist` to
/// distinguish a missing PID from a running non-JVM process.
#[cfg(windows)]
fn arguments(pid: u64, java: &Path) -> Option<String> {
    let jcmd = java.with_file_name("jcmd.exe");
    let mut command = Command::new(&jcmd);
    command.args([&pid.to_string(), "VM.command_line"]);
    if let Ok(output) = finish(command) {
        return Some(output);
    }
    let filter = format!("PID eq {pid}");
    let shown = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&shown.stdout);
    let token = format!("\"{pid}\"");
    stdout
        .lines()
        .any(|line| line.split(',').nth(1).is_some_and(|col| col.trim() == token))
        .then(String::new)
}

fn agent(args: &str) -> Agent {
    let options = args.split_whitespace().find_map(|word| {
        let at = ["-agentlib:jdwp=", "-Xrunjdwp:"]
            .iter()
            .find_map(|name| word.find(name).map(|at| at + name.len()));
        at.map(|at| &word[at..])
    });
    let Some(options) = options else {
        return Agent::None;
    };
    let get = |key: &str| {
        options
            .split(',')
            .filter_map(|option| option.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    };
    if get("server") != Some("y") {
        return Agent::Calls;
    }
    if get("onjcmd") == Some("y") {
        return Agent::Asleep;
    }
    Agent::Listens(get("address").and_then(address))
}

/// `5005`, `*:5005`, `localhost:5005` or `[::1]:5005`; none if the JVM chooses the port.
fn address(text: &str) -> Option<(String, u16)> {
    let (host, port) = text.trim().rsplit_once(':').unwrap_or(("", text.trim()));
    let port = port.parse().ok().filter(|port| *port != 0)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = match host {
        "" | "*" | "0.0.0.0" | "::" => "localhost",
        host => host,
    };
    Some((host.to_owned(), port))
}

fn ask(pid: u64, java: &Path) -> anyhow::Result<(String, u16)> {
    let dir = std::env::temp_dir().join(format!("semadex-listener-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("Listener.java");
    let said = std::fs::write(&file, LISTENER)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            let mut command = Command::new(java);
            command.arg(&file).arg(pid.to_string());
            finish(command)
        });
    std::fs::remove_dir_all(&dir).ok();
    // `dt_socket:localhost:41235`
    said?
        .lines()
        .rev()
        .find_map(|line| address(line.trim().strip_prefix("dt_socket:")?))
        .with_context(|| {
            format!("Process {pid} doesn't listen for a debugger; one may be connected already")
        })
}

/// What a command prints, if it ends soon and well.
fn finish(mut command: Command) -> anyhow::Result<String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Cannot run {name}"))?;
    let end = Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if Instant::now() > end {
            child.kill().ok();
            child.wait().ok();
            anyhow::bail!("The JVM did not answer {name}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output()?;
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(said);
    }
    let errors = String::from_utf8_lossy(&output.stderr).into_owned() + &said;
    let why = errors
        .lines()
        .find(|line| !line.starts_with("Picked up ") && !line.trim().is_empty())
        .unwrap_or("no reason given");
    anyhow::bail!("{name}: {}", why.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_tell_where_a_jvm_listens() {
        let at = |host: &str| Agent::Listens(Some((host.to_owned(), 5005)));
        for (args, expected) in [
            ("java -jar a.jar", Agent::None),
            ("java -agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address=*:5005 -jar a.jar", at("localhost")),
            ("java -Xdebug -Xrunjdwp:transport=dt_socket,server=y,address=5005 a.Main", at("localhost")),
            ("java a.Main -Dx=1 -agentlib:jdwp=transport=dt_socket,server=y,address=[fe80::1]:5005", at("fe80::1")),
            ("java -agentlib:jdwp=transport=dt_socket,server=y a.Main", Agent::Listens(None)),
            ("java -agentlib:jdwp=transport=dt_socket,server=y,address=localhost:0 a.Main", Agent::Listens(None)),
            ("java -agentlib:jdwp=transport=dt_socket,address=localhost:5005 a.Main", Agent::Calls),
            ("java -agentlib:jdwp=transport=dt_socket,server=y,onjcmd=y,address=5005 a.Main", Agent::Asleep),
        ] {
            assert_eq!(agent(args), expected, "{args}");
        }
    }
}
