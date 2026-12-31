//! OS-specific helpers for Windows and Unix: path normalization, command/wrapper resolution,
//! cache directories, and process-tree cleanup.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Whether `s` begins with a Windows drive prefix (`C:\` or `C:/`).
pub fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

/// Strips Windows verbatim prefixes (`\\?\` and `\\?\UNC\`) for ordinary paths and uppercases
/// the drive letter so path maps and prefix checks stay consistent.
pub fn normalize_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let Some(s) = path.to_str() else { return path };
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\").or_else(|| s.strip_prefix(r"\\?\unc\")) {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        let stripped = s.strip_prefix(r"\\?\").filter(|rest| rest.len() < 248).unwrap_or(s);
        if has_drive_prefix(stripped) {
            let mut out = String::with_capacity(stripped.len());
            out.push(stripped.as_bytes()[0].to_ascii_uppercase() as char);
            out.push_str(&stripped[1..]);
            return PathBuf::from(out);
        }
        PathBuf::from(stripped)
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Canonicalizes a path without leaving Windows `\\?\` verbatim prefixes on ordinary paths.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(normalize_path)
}

/// Forward-slash normalized path string for `tsrs`, `git`, `NODE_OPTIONS`, and uniform output.
pub fn slash(path: &Path) -> String {
    let clean = normalize_path(path.to_path_buf());
    let s = clean.to_string_lossy();
    if cfg!(windows) { s.replace('\\', "/") } else { s.into_owned() }
}

/// Filesystem root suitable for TypeScript `rootDir` (`C:/` on Windows drive paths, `/` on Unix).
pub fn root_dir(path: &Path) -> String {
    let s = slash(path);
    if has_drive_prefix(&s) { s[..3].to_owned() } else { "/".into() }
}

/// Path formatted for `NODE_OPTIONS` (`--require "..."`): Node parses `\` inside double quotes as
/// an escape sequence, so forward slashes avoid corrupted Windows paths.
pub fn node_options_path(path: &Path) -> String {
    slash(path)
}

/// User cache root (`XDG_CACHE_HOME`, Windows `LOCALAPPDATA`, `$HOME/.cache`, or temp dir).
pub fn cache_dir() -> PathBuf {
    let var = |n: &str| std::env::var_os(n).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = var("XDG_CACHE_HOME")
        .or_else(|| if cfg!(windows) { var("LOCALAPPDATA").or_else(|| var("USERPROFILE").map(|h| h.join(".cache"))) } else { None })
        .or_else(|| var("HOME").map(|h| h.join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    normalize_path(base.join("semadex"))
}

/// Looks up an executable or Windows `.cmd`/`.bat`/`.exe` wrapper at a given base path.
pub fn existing_bin(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let normalized = PathBuf::from(path.to_string_lossy().replace('/', "\\"));
        if normalized.extension().is_some() {
            return normalized.is_file().then_some(normalized);
        }
        for ext in ["exe", "cmd", "bat", "com"] {
            let mut candidate = normalized.as_os_str().to_os_string();
            candidate.push(".");
            candidate.push(ext);
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return Some(p);
            }
        }
        normalized.is_file().then_some(normalized)
    }
    #[cfg(not(windows))]
    {
        path.is_file().then(|| path.to_path_buf())
    }
}

/// Searches `PATH` (including `PATHEXT` on Windows) for a bare program name.
pub fn find_in_path(name: &str, path_env: Option<&str>) -> Option<PathBuf> {
    let p = Path::new(name);
    if name.contains('/') || (cfg!(windows) && name.contains('\\')) {
        return existing_bin(p);
    }
    let path_os = match path_env {
        Some(v) => std::ffi::OsString::from(v),
        None => std::env::var_os("PATH")?,
    };
    for dir in std::env::split_paths(&path_os) {
        if let Some(found) = existing_bin(&dir.join(name)) {
            return Some(found);
        }
    }
    None
}

/// Builds a `Command` that resolves `.cmd`/`.bat`/`.exe` wrappers on Windows (such as `npm.cmd`,
/// `yarn.cmd`, `tsc.cmd`, `vitest.cmd`, `flow.cmd`).
pub fn command(program: &str) -> Command {
    #[cfg(windows)]
    {
        if let Some(resolved) = find_in_path(program, None) {
            return Command::new(resolved);
        }
        Command::new(program)
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

/// Places a spawned command in its own process group (Unix `process_group(0)`, Windows
/// `CREATE_NEW_PROCESS_GROUP`).
pub fn isolate(c: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
        c.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
}

/// Terminates a process tree cleanly (Unix process-group signal; Windows Job Object).
#[cfg(windows)]
pub struct Job {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: Win32 job object handles can be sent and closed from another thread.
unsafe impl Send for Job {}

#[cfg(windows)]
impl Job {
    pub fn new() -> Option<Job> {
        use std::ptr::null_mut;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // SAFETY: CreateJobObjectW and SetInformationJobObject take valid pointers and sizes.
        unsafe {
            let handle = CreateJobObjectW(null_mut(), null_mut());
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
                windows_sys::Win32::Foundation::CloseHandle(handle);
                return None;
            }
            Some(Job { handle })
        }
    }

    pub fn assign(&self, child: &std::process::Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are valid open Win32 handles.
        unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle() as HANDLE) != 0 }
    }

    pub fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.handle` is a valid open Job Object handle.
        unsafe {
            TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is owned exclusively by this Job.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
pub struct Job;

#[cfg(not(windows))]
impl Job {
    pub fn new() -> Option<Job> {
        Some(Job)
    }
    pub fn assign(&self, _child: &std::process::Child) -> bool {
        true
    }
    pub fn terminate(&self) {}
}

/// Creates a directory symlink (or Windows directory junction fallback when symlink privilege is absent).
pub fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return Ok(());
        }
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other("mklink /J failed"))
        }
    }
}
