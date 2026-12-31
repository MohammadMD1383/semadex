//! Joins a PHP process that runs already. Only PHP can open the connection, to the address in its
//! settings. Since version 3.5 Xdebug has a socket on Linux where it can be told to do that. Otherwise
//! the program has to: with `xdebug_connect_to_client()`, or in a request that asks for debugging.

use super::Event;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// Where PHP connects to.
pub enum Door {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener),
}

pub enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Door {
    pub fn next(&self) -> std::io::Result<Stream> {
        match self {
            Door::Tcp(l) => l.accept().map(|(s, _)| Stream::Tcp(s)),
            #[cfg(unix)]
            Door::Unix(l) => l.accept().map(|(s, _)| Stream::Unix(s)),
        }
    }
}

impl Stream {
    pub fn try_clone(&self) -> std::io::Result<Stream> {
        match self {
            Stream::Tcp(s) => s.try_clone().map(Stream::Tcp),
            #[cfg(unix)]
            Stream::Unix(s) => s.try_clone().map(Stream::Unix),
        }
    }

    pub fn close(&self) {
        let _ = match self {
            Stream::Tcp(s) => s.shutdown(Shutdown::Both),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(Shutdown::Both),
        };
    }
}

impl Read for Stream {
    fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(to),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(to),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, from: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(from),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(from),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What is known of a running PHP.
pub struct Joined {
    pub pid: u32,
    pub doors: Vec<Door>,
    /// The socket of the settings, which is ours to remove.
    pub path: Option<PathBuf>,
    /// Those that are connected.
    pub connected: Arc<Mutex<HashSet<u32>>>,
    /// Xdebug can be told to connect.
    #[cfg(unix)]
    told: bool,
    #[cfg(unix)]
    version: String,
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::collections::BTreeMap;
    use std::net::ToSocketAddrs;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// PHP comes to its next line well within that, unless it waits for something.
    const SOON: Duration = Duration::from_secs(2);

    /// `php -i` with the settings of the process: `xdebug.client_port => 9003 => 9003`.
    fn settings(pid: u32) -> BTreeMap<String, String> {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let read = |name: &str| -> Vec<String> {
            let all = std::fs::read(proc.join(name)).unwrap_or_default();
            all.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
        };
        let Ok(program) = std::fs::read_link(proc.join("exe")) else { return BTreeMap::new() };
        let is_php = program.file_name().is_some_and(|n| n.to_string_lossy().contains("php"));
        if !is_php {
            return BTreeMap::new();
        }
        let mut c = Command::new(program);
        let words = read("cmdline");
        let mut words = words.iter().skip(1);
        while let Some(w) = words.next() {
            match w.as_str() {
                "-c" | "-d" | "-y" => {
                    c.arg(w).args(words.next());
                }
                "-n" => {
                    c.arg(w);
                }
                w if ["-c", "-d", "-y"].iter().any(|o| w.starts_with(o)) => {
                    c.arg(w);
                }
                w if w.starts_with('-') => {}
                _ => break,
            }
        }
        c.args(["-d", "xdebug.start_with_request=no", "-i"]).env_clear().envs(read("environ").iter().filter_map(|e| e.split_once('=')));
        if let Ok(cwd) = std::fs::read_link(proc.join("cwd")) {
            c.current_dir(cwd);
        }
        let out = c.stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| o.stdout).unwrap_or_default();
        let text = String::from_utf8_lossy(&out);
        let mut found: BTreeMap<String, String> = text
            .lines()
            .filter(|l| l.starts_with("xdebug."))
            .filter_map(|l| {
                let mut parts = l.split(" => ");
                Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
            })
            .collect();
        if let Some(v) = text.lines().find_map(|l| l.trim().strip_prefix("with Xdebug v")) {
            found.insert("version".into(), v.split([',', ' ']).next().unwrap_or("").to_owned());
        }
        found
    }

    fn is_alive(pid: u32) -> bool {
        // Ended, but nobody has asked how.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        if status.lines().any(|l| l.starts_with("State:") && l.contains('Z')) {
            return false;
        }
        // SAFETY: signal 0 only asks.
        unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
    }

    /// Whether a process is `of`, or was started by it: servers have workers.
    pub fn belongs(pid: u32, of: u32) -> bool {
        let mut at = pid;
        for _ in 0..20 {
            if at == of {
                return true;
            }
            let status = std::fs::read_to_string(format!("/proc/{at}/status")).unwrap_or_default();
            match status.lines().find_map(|l| l.strip_prefix("PPid:")).and_then(|p| p.trim().parse().ok()) {
                Some(p) if p > 1 => at = p,
                _ => return false,
            }
        }
        false
    }

    fn family(pid: u32) -> Vec<u32> {
        let all = std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok());
        let mut all: Vec<u32> = all.filter(|p| *p != pid && belongs(*p, pid)).collect();
        all.insert(0, pid);
        all
    }

    impl Joined {
        pub fn new(pid: u32) -> Result<Joined, String> {
            if !is_alive(pid) {
                return Err(format!("there is no process {pid}"));
            }
            // Loaded extensions are mapped. Without the right to look, it is tried.
            let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default();
            let is_php = maps.contains("php");
            if !maps.is_empty() && !maps.contains("xdebug") {
                let what = if is_php { "runs without the extension Xdebug" } else { "doesn't run PHP with Xdebug" };
                return Err(format!("process {pid} {what}, and it can't be added to a running program; start it again with `semadex debug start -- php …`"));
            }
            let set = settings(pid);
            let get = |k: &str, or: &str| set.get(k).filter(|v| !v.is_empty() && *v != "no value").cloned().unwrap_or_else(|| or.to_owned());
            let version = get("version", "");
            let (host, port) = (get("xdebug.client_host", "localhost"), get("xdebug.client_port", "9003"));
            let mut path = None;
            let doors = if let Some(p) = host.strip_prefix("unix://") {
                let door = UnixListener::bind(p).map_err(|e| format!("PHP connects to the socket {p}, which can't be opened: {e}"))?;
                path = Some(PathBuf::from(p));
                vec![Door::Unix(door)]
            } else {
                let port: u16 = port.parse().map_err(|_| format!("xdebug.client_port is {port}"))?;
                let all = (host.as_str(), port).to_socket_addrs().map_err(|e| format!("PHP connects to {host}, which isn't found: {e}"))?;
                let mut doors = Vec::new();
                let mut why = String::new();
                for a in all.collect::<HashSet<_>>() {
                    match TcpListener::bind(a) {
                        Ok(l) => doors.push(Door::Tcp(l)),
                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                            return Err(format!("PHP connects to {host}:{port}, where another program listens already, such as an IDE; end that first"));
                        }
                        Err(e) => why = e.to_string(),
                    }
                }
                if doors.is_empty() {
                    return Err(format!("PHP connects to {host}:{port} (xdebug.client_host), and that isn't this machine: {why}"));
                }
                doors
            };
            let new = version.split('.').filter_map(|n| n.parse::<u32>().ok()).take(2).collect::<Vec<_>>() >= vec![3, 5];
            let off = get("xdebug.control_socket", "default") == "no";
            Ok(Joined { pid, doors, path, connected: Arc::default(), told: cfg!(target_os = "linux") && (new || version.is_empty()) && !off, version })
        }

        /// Has PHP connect, again for each request of a server, until the process ends.
        pub fn watch(&self, to: Sender<Event>) {
            let (pid, connected, told) = (self.pid, self.connected.clone(), self.told);
            let say = |to: &Sender<Event>, text: String| {
                let _ = to.send(Event::Output("console", text + "\n"));
            };
            if !told {
                let why = if cfg!(target_os = "linux") { format!("Xdebug {} can't be told to connect; version 3.5 can", self.version) } else { "Outside of Linux, Xdebug can't be told to connect".into() };
                say(&to, format!("{why}. PHP connects when the program calls xdebug_connect_to_client(), which needs Xdebug 3.1, or in a request with XDEBUG_SESSION=1 in its address or a cookie"));
            }
            std::thread::spawn(move || {
                let mut asked: HashSet<u32> = HashSet::new();
                let mut waited = Duration::ZERO;
                let step = Duration::from_millis(100);
                while is_alive(pid) {
                    if told && waited.as_millis().is_multiple_of(500) {
                        for p in family(pid) {
                            if asked.insert(p) {
                                let (connected, to) = (connected.clone(), to.clone());
                                std::thread::spawn(move || ask_often(p, &connected, &to));
                            }
                        }
                    }
                    std::thread::sleep(step);
                    waited += step;
                    if told && waited == SOON && connected.lock().is_ok_and(|c| c.is_empty()) {
                        say(&to, "PHP has not connected yet: it does at the next line it runs, so not while it waits, and a server only does in a request".into());
                    }
                }
                let _ = to.send(Event::Exited(None));
            });
        }
    }

    /// Tells one process to connect whenever it isn't.
    fn ask_often(pid: u32, connected: &Mutex<HashSet<u32>>, to: &Sender<Event>) {
        let is_connected = || connected.lock().is_ok_and(|c| c.contains(&pid));
        while is_alive(pid) {
            if is_connected() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let Ok(said) = super::super::control(&format!("xdebug-ctrl.{pid}"), "pause") else {
                // A server has the socket only during a request.
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            if said.contains("<error") {
                let _ = to.send(Event::Output("console", "Xdebug is loaded, but not for debugging: the program has to start with xdebug.mode=debug or XDEBUG_MODE=debug\n".into()));
                return;
            }
            for _ in 0..200 {
                if said.is_empty() || is_connected() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[cfg(unix)]
pub use unix_impl::belongs;

#[cfg(windows)]
pub fn belongs(pid: u32, of: u32) -> bool {
    pid == of
}

#[cfg(windows)]
impl Joined {
    pub fn new(pid: u32) -> Result<Joined, String> {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        let alive = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                false
            } else {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32;
                CloseHandle(h);
                ok
            }
        };
        if !alive {
            return Err(format!("there is no process {pid}"));
        }
        Err(format!(
            "attaching to a running PHP process ({pid}) is not supported on Windows because Xdebug has no control socket there; start it with `semadex debug start -- php …`"
        ))
    }

    pub fn watch(&self, to: Sender<Event>) {
        let _ = to.send(Event::Exited(None));
    }
}
