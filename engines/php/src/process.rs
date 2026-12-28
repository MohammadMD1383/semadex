//! Programs that a task runs: PHPUnit, git, Composer, and platform helpers.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// What a program said, and whether it succeeded.
pub struct Said {
    pub ok: bool,
    pub out: String,
    pub err: String,
}

/// Strips Windows `\\?\` extended-length path prefixes so paths match PHP/Xdebug/PHPUnit output.
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Canonicalizes `path` and strips any Windows verbatim prefix.
pub fn try_canonical(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(strip_verbatim)
}

/// Best-effort canonicalization without Windows verbatim prefixes.
pub fn canonical(path: &Path) -> PathBuf {
    try_canonical(path).unwrap_or_else(|_| strip_verbatim(path.to_path_buf()))
}

/// Formats a path with forward slashes for consistent cross-platform output.
pub fn slash(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

/// Combines an existing `PHP_INI_SCAN_DIR` value with an additional directory using the OS separator.
pub fn ini_scan_dir(before: &str, extra: &Path) -> String {
    let sep = if cfg!(windows) { ';' } else { ':' };
    format!("{before}{sep}{}", extra.display())
}

/// Returns the `.ini` line to load Xdebug if present in `extension_dir`.
pub fn xdebug_directive(extension_dir: &str) -> Option<&'static str> {
    let dir = Path::new(extension_dir);
    #[cfg(windows)]
    {
        if dir.join("php_xdebug.dll").exists() {
            return Some("zend_extension=php_xdebug.dll\n");
        }
        if dir.join("xdebug.dll").exists() {
            return Some("zend_extension=xdebug.dll\n");
        }
        None
    }
    #[cfg(not(windows))]
    {
        dir.join("xdebug.so").exists().then_some("zend_extension=xdebug\n")
    }
}

/// Returns the `.ini` line to load PCOV if present in `extension_dir`.
pub fn pcov_directive(extension_dir: &str) -> Option<&'static str> {
    let dir = Path::new(extension_dir);
    #[cfg(windows)]
    {
        if dir.join("php_pcov.dll").exists() {
            return Some("extension=php_pcov.dll\npcov.enabled=1\n");
        }
        if dir.join("pcov.dll").exists() {
            return Some("extension=pcov.dll\npcov.enabled=1\n");
        }
        None
    }
    #[cfg(not(windows))]
    {
        dir.join("pcov.so").exists().then_some("extension=pcov\npcov.enabled=1\n")
    }
}

/// Builds a `Command` that resolves `.exe`, `.cmd`, and `.bat` wrappers on Windows.
pub fn command(program: impl AsRef<Path>) -> Command {
    let program = program.as_ref();
    #[cfg(windows)]
    {
        if let Some(resolved) = resolve_windows_program(program) {
            if is_batch(&resolved) {
                let mut c = Command::new(std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into()));
                c.arg("/C").arg(resolved);
                return c;
            }
            return Command::new(resolved);
        }
    }
    Command::new(program)
}

#[cfg(windows)]
fn is_batch(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

#[cfg(windows)]
fn resolve_windows_program(program: &Path) -> Option<PathBuf> {
    let exts = ["exe", "cmd", "bat", "com"];
    let probe = |base: &Path| -> Option<PathBuf> {
        if base.is_file() {
            return Some(base.to_path_buf());
        }
        if base.extension().is_none() {
            for ext in exts {
                let candidate = base.with_extension(ext);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    };
    if program.components().count() > 1 {
        return probe(program);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = probe(&dir.join(program)) {
            return Some(found);
        }
    }
    None
}

/// Keeps a spawned process and its descendants together so they can all be terminated.
pub struct ChildGuard {
    #[cfg(unix)]
    pid: u32,
    #[cfg(windows)]
    job: Option<Job>,
    #[cfg(windows)]
    pid: u32,
}

impl ChildGuard {
    /// Spawns `cmd` in its own process group (Unix) or Job Object (Windows).
    pub fn spawn(cmd: &mut Command) -> std::io::Result<(Child, Self)> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let child = cmd.process_group(0).spawn()?;
            let pid = child.id();
            Ok((child, Self { pid }))
        }
        #[cfg(windows)]
        {
            let job = Job::new();
            let child = cmd.spawn()?;
            if let Some(j) = &job {
                j.assign(&child);
            }
            let pid = child.id();
            Ok((child, Self { job, pid }))
        }
    }

    /// Terminates the spawned process and all of its descendants.
    pub fn kill_tree(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: signal to a process group we created; no-op if already exited.
            unsafe { libc::kill(-(self.pid as i32), libc::SIGKILL) };
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.take() {
                job.terminate();
            } else {
                terminate_pid(self.pid);
            }
        }
    }
}

#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    fn new() -> Option<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // SAFETY: creating an unnamed Job Object and configuring kill-on-close.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }

    fn assign(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: `self.0` is a valid job handle and `child` owns a valid process handle.
        unsafe {
            let _ = AssignProcessToJobObject(self.0, child.as_raw_handle());
        }
    }

    fn terminate(self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.0` is a valid job handle.
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
        drop(self);
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: `self.0` is owned exclusively by this struct.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    // SAFETY: opening and terminating a child process we spawned.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            let _ = TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// Runs a program to its end, or until `end`.
pub fn finish(mut c: Command, end: Instant) -> Result<Said, String> {
    let name = Path::new(c.get_program()).file_name().unwrap_or_default().to_string_lossy().into_owned();
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, mut guard) = ChildGuard::spawn(&mut c).map_err(|e| format!("could not run {name}: {e}"))?;
    fn read(from: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            if let Some(mut from) = from {
                let _ = from.read_to_end(&mut b);
            }
            String::from_utf8_lossy(&b).into_owned()
        })
    }
    let (out, err) = (read(child.stdout.take()), read(child.stderr.take()));
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| format!("{name}: {e}"))? {
            break s;
        }
        if Instant::now() > end {
            guard.kill_tree();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{name} took too long"));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Said { ok: status.success(), out: out.join().unwrap_or_default(), err: err.join().unwrap_or_default() })
}

/// A folder in the one for temporary files, closed to others on Unix and removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Result<Scratch, String> {
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = strip_verbatim(std::env::temp_dir()).join(format!("semadex-php-{}-{time:x}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        #[cfg(not(unix))]
        let _ = &mut builder;
        builder.create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
