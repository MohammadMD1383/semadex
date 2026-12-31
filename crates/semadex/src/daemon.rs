//! One background process per project keeps the engines warm, so a query costs milliseconds.
//! The CLI and the MCP server start it when needed; it leaves by itself when idle.

use crate::error::{Error, Kind, Result};
use crate::ops;
use crate::platform;
use crate::plugin::{CoreTask, TaskSpec};
use crate::workspace::{Workspace, find_root};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ENGINE_IDLE: u64 = 300;
const DAEMON_IDLE: u64 = 900;

#[cfg(unix)]
mod ipc {
    use crate::error::{Error, Result};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::time::Duration;

    pub struct Stream(UnixStream);
    pub struct Listener(UnixListener);

    impl Stream {
        pub fn connect(sock: &Path) -> io::Result<Stream> {
            UnixStream::connect(sock).map(Stream)
        }

        pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(dur)
        }

        pub fn try_clone(&self) -> io::Result<Stream> {
            self.0.try_clone().map(Stream)
        }

        pub fn write_all(&self, buf: &[u8]) -> io::Result<()> {
            (&self.0).write_all(buf)
        }

        pub fn read_to_string(&self, buf: &mut String) -> io::Result<usize> {
            (&self.0).read_to_string(buf)
        }

        pub fn finish_reply(&self) {
            let _ = self.0.shutdown(std::net::Shutdown::Write);
        }

        pub fn authenticate(&self) -> bool {
            true
        }

        pub fn wait_client_close(&self) {}
    }

    impl Read for &Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (&self.0).read(buf)
        }
    }

    impl Listener {
        pub fn bind(sock: &Path) -> Result<Listener> {
            UnixListener::bind(sock).map(Listener).map_err(|e| Error::io(sock.display(), e))
        }

        pub fn accept_each(&self, mut handle: impl FnMut(Stream)) {
            for stream in self.0.incoming().flatten() {
                handle(Stream(stream));
            }
        }
    }

    pub fn open_private(path: &Path) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(path)
    }

    pub fn lock_exclusive(file: &std::fs::File) -> io::Result<()> {
        // SAFETY: the descriptor is open for the whole call; closing the file releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn daemon_cwd() -> PathBuf {
        PathBuf::from("/")
    }

    pub struct DaemonChild(std::process::Child);

    impl DaemonChild {
        pub fn try_exited(&mut self) -> Option<String> {
            self.0.try_wait().ok().flatten().map(|s| s.to_string())
        }
    }

    pub fn spawn_daemon(exe: &Path, root: &Path, sock: &Path, log: std::fs::File) -> io::Result<DaemonChild> {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("daemon")
            .arg(root)
            .arg(sock)
            .current_dir(daemon_cwd())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log);
        // Its own group, so Ctrl-C in the terminal does not reach it.
        crate::platform::isolate_process_group(&mut cmd);
        cmd.spawn().map(DaemonChild)
    }

    use std::path::PathBuf;

    fn signals_to_end() -> libc::sigset_t {
        // SAFETY: plain system calls on a set that lives here.
        unsafe {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, s);
            }
            set
        }
    }

    /// Keeps the signals that end a process for `wait_for_the_end`. Threads and not programs started from here inherit it.
    pub fn hold_the_end() {
        // SAFETY: as above.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signals_to_end(), std::ptr::null_mut()) };
    }

    /// An engine that is at work would go on alone, so it is ended first.
    pub fn wait_for_the_end() {
        let mut which = 0;
        // SAFETY: as above.
        unsafe { libc::sigwait(&signals_to_end(), &mut which) };
    }
}

#[cfg(windows)]
mod ipc {
    use crate::error::{Error, Result};
    use crate::platform;
    use std::io::{self, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    pub struct Stream {
        inner: TcpStream,
        expected: Option<Arc<str>>,
    }

    pub struct Listener {
        inner: TcpListener,
        token: Arc<str>,
    }

    fn read_endpoint(sock: &Path) -> io::Result<(u16, String)> {
        let text = std::fs::read_to_string(sock)?;
        let (port, token) = text
            .trim()
            .split_once(' ')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed daemon endpoint"))?;
        let port = port.parse::<u16>().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok((port, token.to_owned()))
    }

    impl Stream {
        pub fn connect(sock: &Path) -> io::Result<Stream> {
            let (port, token) = read_endpoint(sock)?;
            let inner = TcpStream::connect(("127.0.0.1", port))?;
            let _ = inner.set_nodelay(true);
            (&inner).write_all(format!("{token}\n").as_bytes())?;
            Ok(Stream { inner, expected: None })
        }

        pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
            self.inner.set_read_timeout(dur)
        }

        pub fn try_clone(&self) -> io::Result<Stream> {
            self.inner.try_clone().map(|inner| Stream { inner, expected: None })
        }

        pub fn write_all(&self, buf: &[u8]) -> io::Result<()> {
            (&self.inner).write_all(buf)
        }

        pub fn read_to_string(&self, buf: &mut String) -> io::Result<usize> {
            (&self.inner).read_to_string(buf)
        }

        pub fn finish_reply(&self) {
            let _ = (&self.inner).flush();
            let _ = self.inner.shutdown(Shutdown::Write);
        }

        /// Verifies the per-daemon loopback token on the worker thread so slow peers cannot stall `accept`.
        pub fn authenticate(&self) -> bool {
            let Some(expected) = &self.expected else {
                return true;
            };
            let _ = self.inner.set_read_timeout(Some(Duration::from_secs(5)));
            let mut auth = Vec::with_capacity(96);
            let mut byte = [0u8; 1];
            let mut ok = false;
            while auth.len() < 128 {
                match (&self.inner).read(&mut byte) {
                    Ok(1) if byte[0] == b'\n' => {
                        ok = true;
                        break;
                    }
                    Ok(1) => auth.push(byte[0]),
                    _ => break,
                }
            }
            if !ok {
                return false;
            }
            while auth.last() == Some(&b'\r') {
                auth.pop();
            }
            let matched = platform::constant_time_eq(&auth, expected.as_bytes());
            let _ = self.inner.set_read_timeout(None);
            matched
        }

        /// Waits briefly for the client to observe our FIN and close, preventing WSAECONNRESET on `exit(0)`.
        pub fn wait_client_close(&self) {
            let _ = self.inner.set_read_timeout(Some(Duration::from_millis(250)));
            let mut buf = [0u8; 16];
            while matches!((&self.inner).read(&mut buf), Ok(n) if n > 0) {}
        }
    }

    impl Read for &Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (&self.inner).read(buf)
        }
    }

    impl Listener {
        pub fn bind(sock: &Path) -> Result<Listener> {
            let inner = TcpListener::bind("127.0.0.1:0").map_err(|e| Error::io(sock.display(), e))?;
            let port = inner.local_addr().map_err(|e| Error::io(sock.display(), e))?.port();
            let token: Arc<str> = platform::random_token()?.into();
            // Write atomically in the DACL-protected runtime folder so callers never read half an endpoint.
            let part = sock.with_extension(format!("sock-{}", std::process::id()));
            std::fs::write(&part, format!("{port} {token}\n")).map_err(|e| Error::io(part.display(), e))?;
            std::fs::rename(&part, sock).map_err(|e| {
                let _ = std::fs::remove_file(&part);
                Error::io(sock.display(), e)
            })?;
            Ok(Listener { inner, token })
        }

        pub fn accept_each(&self, mut handle: impl FnMut(Stream)) {
            for inner in self.inner.incoming().flatten() {
                let _ = inner.set_nodelay(true);
                handle(Stream { inner, expected: Some(self.token.clone()) });
            }
        }
    }

    pub fn open_private(path: &Path) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)
    }

    pub fn lock_exclusive(file: &std::fs::File) -> io::Result<()> {
        file.lock()
    }

    pub fn daemon_cwd() -> PathBuf {
        std::env::temp_dir()
    }

    pub struct DaemonChild(std::os::windows::io::OwnedHandle);

    impl DaemonChild {
        pub fn try_exited(&mut self) -> Option<String> {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{HANDLE, STILL_ACTIVE};
            use windows_sys::Win32::System::Threading::GetExitCodeProcess;
            let mut code = 0u32;
            // SAFETY: handle is owned by `self` and `code` is a valid out-pointer.
            let ok = unsafe { GetExitCodeProcess(self.0.as_raw_handle() as HANDLE, &mut code) };
            (ok != 0 && code != STILL_ACTIVE as u32).then(|| format!("exit code: {code}"))
        }
    }

    struct AttrList {
        _storage: Vec<u64>,
        ptr: windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl Drop for AttrList {
        fn drop(&mut self) {
            // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList`.
            unsafe {
                windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList(self.ptr);
            }
        }
    }

    /// Spawns the detached daemon while restricting handle inheritance strictly to `NUL` and the
    /// daemon log file. Without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, `std::process::Command`
    /// passes `bInheritHandles = TRUE` for all inheritable handles, causing callers capturing
    /// `semadex` stdout/stderr via pipes (PowerShell, CI, MCP, tests) to block until daemon exit.
    pub fn spawn_daemon(exe: &Path, root: &Path, sock: &Path, log: std::fs::File) -> io::Result<DaemonChild> {
        use std::ffi::OsStr;
        use std::mem::{size_of, size_of_val, zeroed};
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, EXTENDED_STARTUPINFO_PRESENT,
            GetCurrentProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            UpdateProcThreadAttribute,
        };

        let wide = |s: &OsStr| -> Vec<u16> { s.encode_wide().chain([0]).collect() };

        // SAFETY: Win32 handles are wrapped in OwnedHandle immediately after creation and cleaned up on drop.
        unsafe {
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: null_mut(),
                bInheritHandle: 1,
            };
            let nul_path = wide(OsStr::new("NUL"));
            let nul_raw = CreateFileW(
                nul_path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &sa,
                OPEN_EXISTING,
                0,
                null_mut(),
            );
            if nul_raw.is_null() || nul_raw == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let nul = OwnedHandle::from_raw_handle(nul_raw as RawHandle);

            let mut log_dup_raw: HANDLE = null_mut();
            let cur = GetCurrentProcess();
            if DuplicateHandle(
                cur,
                log.as_raw_handle() as HANDLE,
                cur,
                &mut log_dup_raw,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let log_dup = OwnedHandle::from_raw_handle(log_dup_raw as RawHandle);

            let mut attr_bytes: usize = 0;
            let _ = InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut attr_bytes);
            if attr_bytes == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut storage = vec![0u64; attr_bytes.div_ceil(size_of::<u64>())];
            let list_ptr = storage.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            if InitializeProcThreadAttributeList(list_ptr, 1, 0, &mut attr_bytes) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _attr_guard = AttrList { _storage: storage, ptr: list_ptr };

            let mut inherit_handles: [HANDLE; 2] = [
                nul.as_raw_handle() as HANDLE,
                log_dup.as_raw_handle() as HANDLE,
            ];
            if UpdateProcThreadAttribute(
                list_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit_handles.as_mut_ptr().cast(),
                size_of_val(&inherit_handles),
                null_mut(),
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }

            let mut cmdline: Vec<u16> = Vec::new();
            for (i, arg) in [exe.as_os_str(), OsStr::new("daemon"), root.as_os_str(), sock.as_os_str()]
                .into_iter()
                .enumerate()
            {
                if i > 0 {
                    cmdline.push(b' ' as u16);
                }
                let units: Vec<u16> = arg.encode_wide().collect();
                super::quote_windows_units(&units, &mut cmdline);
            }
            cmdline.push(0);

            let exe_w = wide(exe.as_os_str());
            let cwd_w = wide(daemon_cwd().as_os_str());

            let mut si: STARTUPINFOEXW = zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = nul.as_raw_handle() as HANDLE;
            si.StartupInfo.hStdOutput = nul.as_raw_handle() as HANDLE;
            si.StartupInfo.hStdError = log_dup.as_raw_handle() as HANDLE;
            si.lpAttributeList = list_ptr;

            let mut pi: PROCESS_INFORMATION = zeroed();
            let flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT;
            let ok = CreateProcessW(
                exe_w.as_ptr(),
                cmdline.as_mut_ptr(),
                null(),
                null(),
                1,
                flags,
                null(),
                cwd_w.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            if !pi.hThread.is_null() {
                let _thread = OwnedHandle::from_raw_handle(pi.hThread as RawHandle);
            }
            Ok(DaemonChild(OwnedHandle::from_raw_handle(pi.hProcess as RawHandle)))
        }
    }

    pub fn hold_the_end() {
        platform::win::hold_the_end();
    }

    pub fn wait_for_the_end() {
        platform::win::wait_for_the_end();
    }
}

/// Differs by project, by build of semadex, and by the plugins installed, so a daemon
/// never answers for a version or a plugin set other than the caller's.
fn socket(root: &Path) -> Result<PathBuf> {
    let mut h = DefaultHasher::new();
    root.hash(&mut h);
    env!("CARGO_PKG_VERSION").hash(&mut h);
    let mut stamp = |p: &Path| {
        if let Some(real) = platform::existing_program(p).or_else(|| p.is_file().then(|| p.to_owned()))
            && let Some((mtime, nsec, len, _)) = platform::stamp(&real)
        {
            (real, mtime, nsec, len).hash(&mut h);
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        stamp(&platform::normalize_path(exe));
    }
    for p in crate::plugin::discover().0 {
        stamp(&p.dir.join("plugin.toml"));
        p.engines.iter().for_each(|e| stamp(Path::new(&e.command[0])));
    }
    Ok(platform::runtime_dir()?.join(format!("{:016x}.sock", h.finish())))
}

pub fn root_for(cwd: &Path) -> Result<PathBuf> {
    let cwd = platform::canonical(cwd).map_err(|e| Error::io(cwd.display(), e))?;
    if !cwd.is_dir() {
        return Err(Error::usage(format!("{} is not a folder", cwd.display())));
    }
    Ok(find_root(&cwd, &crate::plugin::discover().0))
}

/// Runs an operation on a project.
pub fn call(root: &Path, op: &str, params: &Value) -> Result<Value> {
    // Tasks run here and not in the daemon, so they see the caller's environment.
    // What an engine does itself needs the engine.
    if matches!(op, "run" | "tasks") {
        let ws = Workspace::new(root.to_owned(), None);
        let here = |t: TaskSpec| t.core.map_or(t.engine.is_none(), CoreTask::is_of_caller);
        if op == "tasks" || here(ws.task(params["task"].as_str().unwrap_or(""), params["cwd"].as_str().map_or(&*ws.root, Path::new))?) {
            return ops::run(&ws, op, params);
        }
    }
    let mut params = params.clone();
    // The program to debug sees the caller's environment too.
    if op == "debug" && params["action"] == "start" {
        let known = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, json!(v.into_string().ok()?))));
        params["env"] = Value::Object(known.collect());
    }
    let within = params["within"].as_u64().map(|s| Duration::from_secs(s.max(1)));
    let begin = Instant::now();
    let sock = socket(root)?;
    let request = json!({"v": 1, "op": op, "params": params}).to_string() + "\n";
    // An agent that calls through MCP sets a limit and hears it then.
    let _waiting = within.is_none().then(|| tell_waiting(sock.clone()));
    // A second try covers a daemon that was just leaving.
    for _ in 0..2 {
        let stream = match ipc::Stream::connect(&sock) {
            Ok(s) => s,
            Err(_) if op == "stop" => return Ok(json!({"stopped": false})),
            Err(_) => start(root, &sock)?,
        };
        let mut answer = String::new();
        // The answer comes in one piece, so this limits the whole wait.
        let left = within.map(|w| w.saturating_sub(begin.elapsed()).max(Duration::from_millis(1)));
        stream.set_read_timeout(left).map_err(|e| Error::io(sock.display(), e))?;
        let sent = stream.write_all(request.as_bytes());
        match sent.and_then(|()| stream.read_to_string(&mut answer)) {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let waited = begin.elapsed().as_secs();
                let changes = if params["apply"] == json!(true) { ", and its changes will be written" } else { "" };
                let loading = loading(&sock).map(|l| format!(" ({l})")).unwrap_or_default();
                return Err(Error::new(
                    Kind::Late,
                    format!("no answer in {waited}s; the work goes on{loading}{changes}, so ask again later"),
                ));
            }
            Ok(_) if !answer.is_empty() => {}
            _ => continue,
        }
        let v: Value = serde_json::from_str(&answer).map_err(|e| Error::internal(e.to_string()))?;
        return if v["ok"] == json!(true) { Ok(v["result"].clone()) } else { Err(Error::from_json(&v["error"])) };
    }
    Err(Error::internal(format!("the background process keeps stopping; see {}", sock.with_extension("log").display())))
}

/// What the engines of a running daemon are loading, and how far they are.
fn loading(sock: &Path) -> Option<String> {
    let stream = ipc::Stream::connect(sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    stream.write_all(b"{\"v\": 1, \"op\": \"loading\"}\n").ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    serde_json::from_str::<Value>(&answer).ok()?["result"].as_str().map(str::to_owned)
}

/// Says on stderr from time to time what a long wait is for, until the sender is dropped.
fn tell_waiting(sock: PathBuf) -> std::sync::mpsc::Sender<()> {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut told = String::new();
        let mut pause = Duration::from_secs(5);
        while wait.recv_timeout(pause) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            if let Some(l) = loading(&sock).filter(|l| *l != told) {
                eprintln!("waiting: {l}");
                told = l;
            }
            pause = (pause * 2).min(Duration::from_secs(60));
        }
    });
    done
}

/// This program. After an upgrade its file is gone while an MCP server still runs it, and Linux
/// can start it again all the same.
fn this_program() -> std::io::Result<PathBuf> {
    let exe = platform::normalize_path(std::env::current_exe()?);
    #[cfg(target_os = "linux")]
    {
        let running = Path::new("/proc/self/exe");
        if !exe.exists() && running.exists() {
            return Ok(running.to_owned());
        }
    }
    Ok(exe)
}

fn start(root: &Path, sock: &Path) -> Result<ipc::Stream> {
    let io = |e: std::io::Error| Error::io(sock.display(), e);
    let lock = ipc::open_private(&sock.with_extension("lock")).map_err(io)?;
    ipc::lock_exclusive(&lock).map_err(io)?;
    if let Ok(s) = ipc::Stream::connect(sock) {
        return Ok(s);
    }
    let _ = std::fs::remove_file(sock);
    let log = ipc::open_private(&sock.with_extension("log")).map_err(io)?;
    log.set_len(0).map_err(io)?;
    let exe = this_program().map_err(io)?;
    let mut child = ipc::spawn_daemon(&exe, root, sock, log).map_err(io)?;
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(10) {
        if let Ok(s) = ipc::Stream::connect(sock) {
            return Ok(s);
        }
        if let Some(status) = child.try_exited() {
            let why = std::fs::read_to_string(sock.with_extension("log")).unwrap_or_default();
            return Err(Error::internal(format!("the background process stopped ({status}): {}", why.trim())));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(Error::internal("the background process did not start in 10s"))
}

fn idle_secs(default: u64) -> Duration {
    Duration::from_secs(std::env::var("SEMADEX_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(default))
}

/// The daemon itself. Returns when it has been idle long enough.
pub fn serve(root: PathBuf, sock: &Path) -> Result<()> {
    ipc::hold_the_end();
    let listener = ipc::Listener::bind(sock)?;
    // Changes when semadex or a plugin is replaced. Nobody calls this daemon any more then.
    let name = socket(&root)?;
    let ws = Arc::new(Workspace::new(root.clone(), Some(sock.with_extension("log"))));
    let (busy, last) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Instant::now())));
    {
        let (ws, busy, last, sock) = (ws.clone(), busy.clone(), last.clone(), sock.to_owned());
        std::thread::spawn(move || {
            let (engine, daemon) = (idle_secs(ENGINE_IDLE), idle_secs(DAEMON_IDLE));
            let limit = crate::memory::limit();
            loop {
                std::thread::sleep((engine / 4).clamp(Duration::from_millis(200), Duration::from_secs(15)));
                ws.stop_idle(engine);
                ws.save_memory(limit, &sock.with_extension("use"));
                let outdated = || socket(&root).is_ok_and(|now| now != name);
                if busy.load(Ordering::SeqCst) == 0 && (last.lock().unwrap().elapsed() > daemon || outdated()) {
                    leave(&ws, &sock);
                }
            }
        });
    }
    {
        let (ws, sock) = (ws.clone(), sock.to_owned());
        std::thread::spawn(move || {
            ipc::wait_for_the_end();
            leave(&ws, &sock);
        });
    }
    let waiting = Arc::new(Waiting::default());
    let next_id = AtomicU64::new(1);
    listener.accept_each(|stream| {
        let (ws, busy, last, sock, waiting) = (ws.clone(), busy.clone(), last.clone(), sock.to_owned(), waiting.clone());
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        busy.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            answer(&ws, &sock, id, &stream, &waiting);
            *last.lock().unwrap() = Instant::now();
            busy.fetch_sub(1, Ordering::SeqCst);
        });
    });
    Ok(())
}

/// Who waits for an answer. Without one they would start another daemon and ask again.
#[derive(Default)]
struct Waiting(Mutex<HashMap<u64, Arc<Mutex<ipc::Stream>>>>);

impl Waiting {
    fn add(&self, id: u64, stream: &ipc::Stream) {
        self.0.lock().unwrap().extend(stream.try_clone().map(|s| (id, Arc::new(Mutex::new(s)))));
    }

    /// Answers one of them. A slow reader holds up nobody else.
    fn reply(&self, id: u64, stream: &ipc::Stream, reply: &str) {
        let own = self.0.lock().unwrap().get(&id).cloned();
        let _writing = own.as_ref().map(|o| o.lock().unwrap());
        self.0.lock().unwrap().remove(&id);
        let _ = stream.write_all(reply.as_bytes());
        stream.finish_reply();
    }

    /// Tells all of them that no answer will come. Nobody is answered while the result is held.
    fn stop(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Mutex<ipc::Stream>>>> {
        let all = self.0.lock().unwrap();
        let reply = json!({"ok": false, "error": Error::internal("stopped by `semadex stop`").to_json()}).to_string();
        for s in all.values() {
            if let Ok(s) = s.try_lock() {
                let _ = s.write_all(reply.as_bytes());
                s.finish_reply();
            }
        }
        all
    }
}

fn leave(ws: &Workspace, sock: &Path) -> ! {
    let _ = std::fs::remove_file(sock);
    let _ = std::fs::remove_file(sock.with_extension("use"));
    ws.stop_all();
    std::process::exit(0)
}

/// Answers one request.
fn answer(ws: &Workspace, sock: &Path, id: u64, stream: &ipc::Stream, waiting: &Waiting) {
    if !stream.authenticate() {
        return;
    }
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() || line.is_empty() {
        return;
    }
    let request: Value = serde_json::from_str(&line).unwrap_or_default();
    let op = request["op"].as_str().unwrap_or("");
    if op == "stop" {
        // Held to the end, so nothing is answered twice.
        let _all = waiting.stop();
        let _ = std::fs::remove_file(sock);
        let _ = std::fs::remove_file(sock.with_extension("use"));
        ws.stop_all();
        let _ = stream.write_all(json!({"ok": true, "result": {"stopped": true}}).to_string().as_bytes());
        stream.finish_reply();
        stream.wait_client_close();
        std::process::exit(0);
    }
    waiting.add(id, stream);
    let result = {
        // Debugging waits for the program, which must not hold up the engines.
        let run = || if op == "debug" { crate::debug::run(ws, &request["params"]) } else { ops::run(ws, op, &request["params"]) };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .unwrap_or_else(|_| Err(Error::internal(format!("`{op}` crashed; the log has the details"))))
    };
    let reply = match result {
        Ok(v) => json!({"ok": true, "result": v}),
        Err(e) => json!({"ok": false, "error": e.to_json()}),
    };
    waiting.reply(id, stream, &crate::text::legible(reply.to_string()));
}

#[cfg(any(windows, test))]
fn quote_windows_units(units: &[u16], out: &mut Vec<u16>) {
    let needs_quotes = units.is_empty() || units.iter().any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
    if !needs_quotes {
        out.extend_from_slice(units);
        return;
    }
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &c in units {
        if c == b'\\' as u16 {
            backslashes += 1;
        } else if c == b'"' as u16 {
            out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            backslashes = 0;
            out.push(c);
        }
    }
    out.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    out.push(b'"' as u16);
}

#[cfg(test)]
mod tests {
    use super::quote_windows_units;

    fn quoted(s: &str) -> String {
        let units: Vec<u16> = s.encode_utf16().collect();
        let mut out = Vec::new();
        quote_windows_units(&units, &mut out);
        String::from_utf16(&out).unwrap()
    }

    #[test]
    fn windows_daemon_arguments_are_quoted() {
        assert_eq!(quoted("daemon"), "daemon");
        assert_eq!(quoted(r"C:\app\semadex.exe"), r"C:\app\semadex.exe");
        assert_eq!(quoted(r"C:\my app\semadex.exe"), r#""C:\my app\semadex.exe""#);
        assert_eq!(quoted(r"C:\my app\"), r#""C:\my app\\""#);
        assert_eq!(quoted(r#"a "b" c"#), r#""a \"b\" c""#);
        assert_eq!(quoted(""), r#""""#);
    }
}
