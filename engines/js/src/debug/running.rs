//! Finds, or opens, the inspector of a Node process that runs already.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Where Node listens when a signal opens the inspector.
const PORT: u16 = 9229;

/// The inspector's address, and whether it was opened for us.
pub fn inspector(pid: i32) -> Result<(String, bool), String> {
    // SAFETY: signal 0 only asks whether the process is there.
    if unsafe { libc::kill(pid, 0) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::ESRCH) { format!("no process {pid}") } else { format!("process {pid}: {e}") });
    }
    // The program's own servers are not to get a request from us.
    let before = ports(pid);
    let asked = started_with_inspector(pid);
    if let Some(url) = before.iter().filter(|p| asked || **p == PORT).find_map(|p| address(*p)) {
        return Ok((url, false));
    }
    // The signal ends a program that does not expect it.
    if !expects_signal(pid) {
        return Err(format!("process {pid} is not Node.js, or was started with --disable-sigusr1"));
    }
    if TcpStream::connect(("127.0.0.1", PORT)).is_ok() {
        return Err(format!("port {PORT}, where Node would listen, is in use by another process"));
    }
    // SAFETY: just a signal, to a process that has a handler for it.
    unsafe { libc::kill(pid, libc::SIGUSR1) };
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(url) = ports(pid).into_iter().filter(|p| !before.contains(p)).find_map(address) {
            return Ok((url, true));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("process {pid} did not open its inspector; it may have its own use for SIGUSR1"))
}

fn is_node(pid: i32) -> bool {
    let name = std::fs::read_link(format!("/proc/{pid}/exe")).ok().or_else(|| {
        let out = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().into())
    });
    // A replaced binary is `node (deleted)`.
    name.as_deref().and_then(Path::file_name).and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("node"))
}

fn expects_signal(pid: i32) -> bool {
    let caught = std::fs::read_to_string(format!("/proc/{pid}/status")).ok().and_then(|s| {
        let mask = s.lines().find_map(|l| l.strip_prefix("SigCgt:"))?;
        u64::from_str_radix(mask.trim(), 16).ok()
    });
    is_node(pid) && caught.is_none_or(|m| m & (1 << (libc::SIGUSR1 - 1)) != 0)
}

/// Whether `--inspect`, which can name any port, is among its arguments or in NODE_OPTIONS.
fn started_with_inspector(pid: i32) -> bool {
    let read = |f: &str| std::fs::read(format!("/proc/{pid}/{f}")).unwrap_or_default();
    let has = |b: &[u8]| b.windows(9).any(|w| w == b"--inspect");
    has(&read("cmdline")) || read("environ").split(|b| *b == 0).any(|v| v.starts_with(b"NODE_OPTIONS=") && has(v))
}

/// The TCP ports a process listens on.
fn ports(pid: i32) -> Vec<u16> {
    let Ok(open) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { 
        // Without /proc, whether anything answers at Node's port has to do.
        let there = is_node(pid) && TcpStream::connect(("127.0.0.1", PORT)).is_ok();
        return if there { vec![PORT] } else { Vec::new() };
    };
    let links = open.flatten().filter_map(|f| std::fs::read_link(f.path()).ok());
    let sockets: Vec<String> = links.filter_map(|l| Some(l.to_str()?.strip_prefix("socket:[")?.trim_end_matches(']').to_owned())).collect();
    let mut out = Vec::new();
    for table in ["tcp", "tcp6"] {
        for l in std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).unwrap_or_default().lines().skip(1) {
            let f: Vec<&str> = l.split_whitespace().collect();
            // 0A is LISTEN.
            if f.len() > 9 && f[3] == "0A" && sockets.iter().any(|s| s == f[9]) {
                out.extend(f[1].rsplit(':').next().and_then(|p| u16::from_str_radix(p, 16).ok()));
            }
        }
    }
    out
}

/// The WebSocket address of the inspector on a port, if that is what listens there.
fn address(port: u16) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    write!(s, "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").ok()?;
    let mut text = Vec::new();
    // It may keep the connection open; what came so far is enough.
    let _ = s.take(1 << 20).read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text);
    let list = text.split_once("\r\n\r\n")?.1;
    let list: Value = serde_json::Deserializer::from_str(list).into_iter().next()?.ok()?;
    let url = list[0]["webSocketDebuggerUrl"].as_str()?;
    Some(format!("ws://127.0.0.1:{port}/{}", url.rsplit('/').next()?))
}
