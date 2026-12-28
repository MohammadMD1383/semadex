//! Finds, or opens, the inspector of a Node process that runs already.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

/// Where Node listens when a signal opens the inspector.
#[cfg(unix)]
const PORT: u16 = 9229;

/// The inspector's address, and whether it was opened for us.
#[cfg(unix)]
pub fn inspector(pid: i32) -> Result<(String, bool), String> {
    // SAFETY: signal 0 only asks whether the process is there.
    if unsafe { libc::kill(pid, 0) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::ESRCH) { format!("no process {pid}") } else { format!("process {pid}: {e}") });
    }
    // The program's own servers are not to get a request from us.
    let asked = started_with_inspector(pid);
    let listening = || ports(pid).into_iter().filter(|p| asked || *p == PORT).find_map(address);
    if has(&started(pid).0, b"--remote-debugging-port") {
        let url = ports(pid).into_iter().find_map(|p| ask(p, "/json/version").map(|v| (p, v))).and_then(|(p, v)| here(p, &v, 3));
        return url.map(|u| (u, false)).ok_or_else(|| format!("browser {pid} does not answer at its debugging port; it is the first process of the browser that listens there"));
    }
    if let Some(url) = listening() {
        return Ok((url, false));
    }
    if program(pid).is_some_and(|n| n.starts_with("bun")) {
        return Err(format!("process {pid} is Bun, which can't be joined while it runs; start it with `debug start -- bun ..`"));
    }
    // The signal ends a program that does not expect it.
    if !expects_signal(pid) {
        return Err(format!("process {pid} is not Node.js, or was started with --disable-sigusr1. Deno has to be started with --inspect, a browser with --remote-debugging-port=9222"));
    }
    if TcpStream::connect(("127.0.0.1", PORT)).is_ok() {
        return Err(format!("port {PORT}, where Node would listen, is in use by another process"));
    }
    // SAFETY: just a signal, to a process that has a handler for it.
    unsafe { libc::kill(pid, libc::SIGUSR1) };
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(url) = listening() {
            return Ok((url, true));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("process {pid} did not open its inspector; it may have its own use for SIGUSR1"))
}

#[cfg(windows)]
pub fn inspector(pid: i32) -> Result<(String, bool), String> {
    let pid_u32 = u32::try_from(pid).map_err(|_| format!("no process {pid}"))?;
    let exe = windows_impl::process_name(pid_u32)?;
    let lower = exe.to_ascii_lowercase();
    let is_browser = ["chrome", "chromium", "msedge", "brave"].iter().any(|b| lower.starts_with(b));
    let is_node = lower == "node.exe" || lower == "node";
    let is_deno = lower == "deno.exe" || lower == "deno";
    let is_bun = lower.starts_with("bun");
    if is_bun {
        return Err(format!("process {pid} is Bun, which can't be joined while it runs; start it with `debug start -- bun ..`"));
    }
    let listen = windows_impl::listening_ports(pid_u32);
    if is_browser {
        if let Some(url) = listen.iter().copied().find_map(|p| ask(p, "/json/version").and_then(|v| here(p, &v, 3))) {
            return Ok((url, false));
        }
        return Err(format!("browser {pid} does not answer at its debugging port; start it with --remote-debugging-port=9222"));
    }
    if is_node || is_deno {
        if let Some(url) = listen.iter().copied().find_map(address) {
            return Ok((url, false));
        }
        return Err(format!(
            "process {pid} has no open inspector; on Windows Node.js cannot enable the inspector via SIGUSR1 — start it with --inspect or use `debug start`"
        ));
    }
    Err(format!("process {pid} ({exe}) is not Node.js, Deno, or a supported browser"))
}

#[cfg(windows)]
pub fn started(pid: i32) -> (Vec<u8>, Vec<u8>) {
    let Ok(pid_u32) = u32::try_from(pid) else { return (Vec::new(), Vec::new()) };
    let name = windows_impl::process_name(pid_u32).unwrap_or_default();
    let mut cmd = name.into_bytes();
    if !cmd.is_empty() {
        cmd.push(0);
    }
    (cmd, Vec::new())
}

#[cfg(windows)]
mod windows_impl {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use std::path::Path;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR, STILL_ACTIVE};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP_STATE_LISTEN, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    pub fn process_name(pid: u32) -> Result<String, String> {
        // SAFETY: handle is wrapped in OwnedHandle immediately; buffer lengths are valid.
        unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                return Err(format!("no process {pid}"));
            }
            let _handle = OwnedHandle::from_raw_handle(raw as RawHandle);
            let mut code = 0u32;
            if GetExitCodeProcess(raw, &mut code) == 0 || code != STILL_ACTIVE as u32 {
                return Err(format!("no process {pid}"));
            }
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(raw, 0, buf.as_mut_ptr(), &mut len) == 0 {
                return Ok(String::new());
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            Ok(Path::new(&full).file_name().and_then(|n| n.to_str()).unwrap_or(&full).to_owned())
        }
    }

    pub fn listening_ports(pid: u32) -> Vec<u16> {
        let mut out = Vec::new();
        collect_v4(pid, &mut out);
        collect_v6(pid, &mut out);
        out.sort_unstable();
        out.dedup();
        out
    }

    fn collect_v4(pid: u32, out: &mut Vec<u16>) {
        // SAFETY: GetExtendedTcpTable writes MIB_TCPTABLE_OWNER_PID into a properly sized buffer.
        unsafe {
            let mut size = 0u32;
            let status = GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
            if status != ERROR_INSUFFICIENT_BUFFER || size == 0 {
                return;
            }
            let mut buf = vec![0u8; size as usize];
            if GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) != NO_ERROR {
                return;
            }
            let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
            let count = table.dwNumEntries as usize;
            let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);
            for r in rows {
                if r.dwOwningPid == pid && r.dwState == MIB_TCP_STATE_LISTEN as u32 {
                    let port = u16::from_be((r.dwLocalPort & 0xffff) as u16);
                    if port != 0 {
                        out.push(port);
                    }
                }
            }
        }
    }

    fn collect_v6(pid: u32, out: &mut Vec<u16>) {
        // SAFETY: GetExtendedTcpTable writes MIB_TCP6TABLE_OWNER_PID into a properly sized buffer.
        unsafe {
            let mut size = 0u32;
            let status = GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_LISTENER, 0);
            if status != ERROR_INSUFFICIENT_BUFFER || size == 0 {
                return;
            }
            let mut buf = vec![0u8; size as usize];
            if GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) != NO_ERROR {
                return;
            }
            let table = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
            let count = table.dwNumEntries as usize;
            let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);
            for r in rows {
                if r.dwOwningPid == pid && r.dwState == MIB_TCP_STATE_LISTEN as u32 {
                    let port = u16::from_be((r.dwLocalPort & 0xffff) as u16);
                    if port != 0 {
                        out.push(port);
                    }
                }
            }
        }
    }
}

/// The name of the file that a process runs.
#[cfg(unix)]
fn program(pid: i32) -> Option<String> {
    let name = std::fs::read_link(format!("/proc/{pid}/exe")).ok().or_else(|| {
        let out = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().into())
    });
    Some(name?.file_name()?.to_str()?.to_owned())
}

#[cfg(unix)]
fn is_node(pid: i32) -> bool {
    // A replaced binary is `node (deleted)`.
    program(pid).is_some_and(|n| n.starts_with("node"))
}

#[cfg(unix)]
fn expects_signal(pid: i32) -> bool {
    let caught = std::fs::read_to_string(format!("/proc/{pid}/status")).ok().and_then(|s| {
        let mask = s.lines().find_map(|l| l.strip_prefix("SigCgt:"))?;
        u64::from_str_radix(mask.trim(), 16).ok()
    });
    let refuses = || asked_for(pid, b"--disable-sigusr1");
    is_node(pid) && caught.map_or_else(|| !refuses(), |m| m & (1 << (libc::SIGUSR1 - 1)) != 0)
}

/// Whether `--inspect`, which can name any port, is among its arguments or in NODE_OPTIONS.
#[cfg(unix)]
fn started_with_inspector(pid: i32) -> bool {
    asked_for(pid, b"--inspect")
}

#[cfg(unix)]
fn asked_for(pid: i32, option: &[u8]) -> bool {
    let (arguments, environment) = started(pid);
    has(&arguments, option) || environment.split(|b| *b == 0).any(|v| v.starts_with(b"NODE_OPTIONS=") && has(v, option))
}

/// The arguments, with the program first, and the environment of a process, each ended by a zero.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn started(pid: i32) -> (Vec<u8>, Vec<u8>) {
    let read = |with: &str| std::fs::read(format!("/proc/{pid}/{with}")).unwrap_or_default();
    (read("cmdline"), read("environ"))
}

#[cfg(target_os = "macos")]
pub fn started(pid: i32) -> (Vec<u8>, Vec<u8>) {
    let mut all = vec![0u8; 1 << 20];
    let (mut size, mut name) = (all.len(), [libc::CTL_KERN, libc::KERN_PROCARGS2, pid]);
    // SAFETY: the name has three parts, and the buffer is as large as said.
    let r = unsafe { libc::sysctl(name.as_mut_ptr(), 3, all.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    all.truncate(if r == 0 { size } else { 0 });
    split(&all).unwrap_or_default()
}

/// How many arguments, the path of the program, zeros, the arguments, the environment.
#[cfg(any(target_os = "macos", test))]
fn split(all: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (count, rest) = all.split_first_chunk::<4>()?;
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    let mut ends = rest.iter().enumerate().filter(|(_, b)| **b == 0).map(|(i, _)| i + 1);
    let end = ends.nth((u32::from_ne_bytes(*count) as usize).checked_sub(1)?)?;
    Some((rest[..end].to_vec(), rest[end..].to_vec()))
}

#[test]
fn arguments_and_environment_are_told_apart() {
    let mut all = 2u32.to_ne_bytes().to_vec();
    all.extend(b"/bin/node\0\0\0node\0a.js\0NODE_OPTIONS=--inspect\0HOME=/\0");
    assert_eq!(split(&all), Some((b"node\0a.js\0".to_vec(), b"NODE_OPTIONS=--inspect\0HOME=/\0".to_vec())));
    assert_eq!(split(b""), None);
}

#[cfg(unix)]
fn has(all: &[u8], part: &[u8]) -> bool {
    all.windows(part.len()).any(|w| w == part)
}

/// The TCP ports a process listens on.
#[cfg(unix)]
fn ports(pid: i32) -> Vec<u16> {
    let Ok(open) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        // `n127.0.0.1:9229` and `n*:80`, one for each socket.
        let o = std::process::Command::new("lsof").args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-Fn", "-p", &pid.to_string()]).output();
        let text = o.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        return text.lines().filter_map(|l| l.strip_prefix('n')?.rsplit(':').next()?.parse().ok()).collect();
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
    here(port, &ask(port, "/json/list")?[0], 1)
}

/// The address that an inspector names, as it is from here, with so many parts of its path.
fn here(port: u16, said: &Value, parts: usize) -> Option<String> {
    let url = said["webSocketDebuggerUrl"].as_str()?;
    let start = url.rmatch_indices('/').nth(parts - 1)?.0;
    Some(format!("ws://127.0.0.1:{port}{}", &url[start..]))
}

fn ask(port: u16, path: &str) -> Option<Value> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").ok()?;
    let mut text = Vec::new();
    // It may keep the connection open; what came so far is enough.
    let _ = s.take(1 << 20).read_to_end(&mut text);
    let text = String::from_utf8_lossy(&text);
    let body = text.split_once("\r\n\r\n")?.1;
    serde_json::Deserializer::from_str(body).into_iter().next()?.ok()
}
