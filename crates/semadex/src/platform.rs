//! Platform-specific paths, user directories, executables, and process-tree helpers.

use crate::error::{Error, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// File identity stamp: `(mtime_secs, mtime_nanos, len, inode_or_zero)`.
pub type Stamp = (i64, i64, u64, u64);

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Whether `s` begins with a Windows drive prefix such as `C:` or `c:`.
pub fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Whether `s` looks like an absolute path on either Unix or Windows (including UNC paths).
pub fn is_absolute_any(s: &str) -> bool {
    s.starts_with('/') || s.starts_with('\\') || has_drive_prefix(s)
}

/// Whether `s` contains a path separator or drive prefix.
pub fn has_path_syntax(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || has_drive_prefix(s)
}

/// Strips the Windows verbatim `\\?\` prefix when safe and normalizes drive letter casing.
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

/// Canonicalizes a path without leaving Windows verbatim `\\?\` prefixes on ordinary paths.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    path.canonicalize().map(normalize_path)
}

/// Renders a path with `/` separators so display output, regexes, and git arguments stay uniform.
pub fn slash(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        path.display().to_string()
    }
}

/// The current user's home folder.
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env_path("USERPROFILE").or_else(|| env_path("HOME"))
    }
    #[cfg(not(windows))]
    {
        env_path("HOME")
    }
}

/// The current user's data folder (`XDG_DATA_HOME`, else `%LOCALAPPDATA%` on Windows or `~/.local/share`).
pub fn data_dir() -> Option<PathBuf> {
    let explicit = env_path("XDG_DATA_HOME");
    #[cfg(windows)]
    {
        explicit.or_else(|| env_path("LOCALAPPDATA")).or_else(|| Some(home_dir()?.join(".local").join("share")))
    }
    #[cfg(not(windows))]
    {
        explicit.or_else(|| Some(home_dir()?.join(".local").join("share")))
    }
}

/// The current user's cache folder (`XDG_CACHE_HOME`, else `%LOCALAPPDATA%` on Windows or `~/.cache`).
pub fn cache_dir() -> PathBuf {
    let explicit = env_path("XDG_CACHE_HOME").filter(|d| d.is_absolute());
    #[cfg(windows)]
    {
        explicit
            .or_else(|| env_path("LOCALAPPDATA"))
            .or_else(|| home_dir().map(|h| h.join(".cache")))
            .unwrap_or_else(std::env::temp_dir)
    }
    #[cfg(not(windows))]
    {
        explicit.or_else(|| home_dir().map(|h| h.join(".cache"))).unwrap_or_else(std::env::temp_dir)
    }
}

/// Modification stamp of a file for change detection.
pub fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.mtime(), m.mtime_nsec(), m.len(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let (secs, nanos) = m.modified().ok().map_or((0, 0), |t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as i64),
            Err(e) => (-(e.duration().as_secs() as i64), -(e.duration().subsec_nanos() as i64)),
        });
        Some((secs, nanos, m.len(), 0))
    }
}

#[cfg(windows)]
fn has_windows_exe_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "exe" | "cmd" | "bat" | "com"))
}

#[cfg(windows)]
fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(ext);
    PathBuf::from(os)
}

/// Finds an executable or script wrapper at `path`, preferring `.exe`/`.cmd`/`.bat` on Windows so
/// project wrappers like `./gradlew` resolve to `gradlew.bat` even when the Unix `gradlew` sits beside it.
pub fn existing_program(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let native = |p: PathBuf| -> PathBuf {
            match p.to_str() {
                Some(s) if s.contains('/') => PathBuf::from(s.replace('/', "\\")),
                _ => p,
            }
        };
        if has_windows_exe_ext(path) {
            return path.is_file().then(|| native(path.to_owned()));
        }
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            let candidate = append_ext(path, ext);
            if candidate.is_file() {
                return Some(native(candidate));
            }
        }
        path.is_file().then(|| native(path.to_owned()))
    }
    #[cfg(not(windows))]
    {
        path.is_file().then(|| path.to_owned())
    }
}

/// Resolves a program name or relative/absolute path to the file to run, searching `PATH` on Windows
/// so `.cmd`/`.bat` wrappers (`npm`, `mvn`, `gradle`, `composer`, etc.) execute reliably.
pub fn resolve_program(program: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let p = Path::new(program);
    if has_path_syntax(program) {
        let candidate = if p.is_absolute() {
            p.to_owned()
        } else if let Some(dir) = cwd {
            dir.join(p)
        } else {
            p.to_owned()
        };
        return existing_program(&candidate);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if let Some(found) = existing_program(&dir.join(program)) {
            return Some(found);
        }
    }
    None
}

/// Builds a [`Command`] resolving `.exe`/`.cmd`/`.bat` wrappers on Windows while preserving Unix behavior.
pub fn command(program: &str, cwd: Option<&Path>) -> Command {
    #[cfg(windows)]
    {
        if let Some(resolved) = resolve_program(program, cwd) {
            return Command::new(resolved);
        }
        Command::new(program)
    }
    #[cfg(not(windows))]
    {
        let _ = cwd;
        Command::new(program)
    }
}

/// Base name of a program for matching debugger/build-tool lists, stripping `.exe`/`.cmd`/`.bat` on Windows.
pub fn program_name(program: &str) -> String {
    let name = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or("");
    #[cfg(windows)]
    {
        let lower = name.to_ascii_lowercase();
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            if lower.ends_with(ext) {
                return name[..name.len() - ext.len()].to_owned();
            }
        }
    }
    name.to_owned()
}

/// Case-insensitive program name comparison on Windows, exact on Unix.
pub fn same_program(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Prevents flashing console windows on Windows when spawning background child processes.
pub fn hide_window(c: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = c;
    }
}

/// Places a spawned child in its own process group (and without a console window on Windows).
pub fn isolate_process_group(c: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

/// Sends a graceful stop signal to an isolated process group on Windows (`CTRL_BREAK_EVENT`).
#[cfg(windows)]
pub fn send_ctrl_break(pid: u32) {
    // SAFETY: sends CTRL_BREAK_EVENT to a process group created with CREATE_NEW_PROCESS_GROUP.
    unsafe {
        windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(
            windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
            pid,
        );
    }
}

/// Process-tree ownership guard. On Windows this is a Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so every child and grandchild terminates automatically
/// when killed or when the parent process exits unexpectedly.
#[cfg(windows)]
pub struct Job(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: Win32 Job Object kernel handles are thread-safe to assign, terminate, and close.
unsafe impl Send for Job {}
#[cfg(windows)]
// SAFETY: Win32 Job Object kernel handles are thread-safe to assign, terminate, and close.
unsafe impl Sync for Job {}

#[cfg(windows)]
impl Job {
    pub fn new() -> Option<Job> {
        use std::mem::{size_of, zeroed};
        use std::ptr::null;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // SAFETY: CreateJobObjectW and SetInformationJobObject take plain POD structs.
        unsafe {
            let handle = CreateJobObjectW(null(), null());
            if handle.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(handle);
                return None;
            }
            Some(Job(handle))
        }
    }

    pub fn assign(&self, child: &std::process::Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are valid kernel handles while `self` and `child` live.
        unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) != 0 }
    }

    pub fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.0` is a valid job object handle.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned by this `Job` and closed once here.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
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

/// Private per-user runtime directory for daemon IPC state, locks, and logs.
pub fn runtime_dir() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = match env_path("XDG_RUNTIME_DIR").filter(|d| d.is_dir()) {
            Some(d) => d.join("semadex"),
            None => std::env::temp_dir().join(format!("semadex-{uid}")),
        };
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&dir)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(Error::io(dir.display(), e));
        }
        let m = std::fs::symlink_metadata(&dir).map_err(|e| Error::io(dir.display(), e))?;
        if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
            return Err(Error::io(dir.display(), "is not a private folder of this user; remove it"));
        }
        Ok(dir)
    }
    #[cfg(windows)]
    {
        win::runtime_dir()
    }
}

/// Whether a process with the given PID is still running.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks whether the process exists and is reachable.
        let exists = unsafe { libc::kill(pid as i32, 0) } == 0;
        #[cfg(target_os = "linux")]
        if exists
            && let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(after) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start())
            && after.starts_with('Z')
        {
            return false;
        }
        #[cfg(target_os = "macos")]
        if exists
            && let Ok(out) = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
        {
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            if stat.is_empty() || stat.starts_with('Z') {
                return false;
            }
        }
        exists
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        // SAFETY: handle is wrapped in OwnedHandle immediately; exit code pointer is valid.
        unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                return false;
            }
            let _handle = OwnedHandle::from_raw_handle(raw as RawHandle);
            let mut code = 0u32;
            GetExitCodeProcess(raw, &mut code) != 0 && code == STILL_ACTIVE as u32
        }
    }
}

/// Reads the executable path of a running process by PID on Windows (for `debug attach`).
#[cfg(windows)]
pub fn process_image_name(pid: u32) -> Option<String> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    // SAFETY: handle is wrapped in OwnedHandle immediately; buffer length is passed accurately.
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return None;
        }
        let _handle = OwnedHandle::from_raw_handle(raw as RawHandle);
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(raw, 0, buf.as_mut_ptr(), &mut len) == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Cryptographically secure 256-bit hex token for authenticating loopback daemon IPC on Windows.
#[cfg(windows)]
pub fn random_token() -> Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0u8; 32];
    // SAFETY: `bytes` is a valid mutable 32-byte buffer.
    let status = unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status != 0 {
        return Err(Error::internal(format!("BCryptGenRandom failed with status {status:#x}")));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Constant-time byte comparison for IPC token verification.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(windows)]
pub mod win {
    use super::{Error, Result, env_path};
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::{Condvar, Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetTokenInformation,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_OWNER,
        TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW,
        INVALID_FILE_ATTRIBUTES,
    };
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    struct CurrentToken {
        user: Box<[u64; 32]>,
        owner: Box<[u64; 32]>,
    }

    impl CurrentToken {
        fn query() -> io::Result<CurrentToken> {
            let mut user = Box::new([0u64; 32]);
            let mut owner = Box::new([0u64; 32]);
            // SAFETY: token handle is wrapped in OwnedHandle; buffers are 8-byte aligned.
            unsafe {
                let mut raw_token: HANDLE = null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let token = OwnedHandle::from_raw_handle(raw_token as RawHandle);
                let mut written = 0u32;
                if GetTokenInformation(
                    token.as_raw_handle() as HANDLE,
                    TokenUser,
                    user.as_mut_ptr().cast(),
                    std::mem::size_of_val(&*user) as u32,
                    &mut written,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if GetTokenInformation(
                    token.as_raw_handle() as HANDLE,
                    TokenOwner,
                    owner.as_mut_ptr().cast(),
                    std::mem::size_of_val(&*owner) as u32,
                    &mut written,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(CurrentToken { user, owner })
        }

        fn user_sid(&self) -> PSID {
            // SAFETY: `user` holds a valid `TOKEN_USER`.
            unsafe { (*self.user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }

        fn owner_sid(&self) -> PSID {
            // SAFETY: `owner` holds a valid `TOKEN_OWNER`.
            unsafe { (*self.owner.as_ptr().cast::<TOKEN_OWNER>()).Owner }
        }

        fn sid_string(sid: PSID) -> io::Result<String> {
            // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string freed via LocalFree.
            unsafe {
                let mut text = null_mut();
                if ConvertSidToStringSidW(sid, &mut text) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let len = (0..).take_while(|&i| *text.add(i) != 0).count();
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                LocalFree(text.cast());
                Ok(s)
            }
        }
    }

    fn is_trusted_sid(sid: PSID, token: &CurrentToken) -> bool {
        if sid.is_null() {
            return false;
        }
        // SAFETY: `sid`, `user_sid`, and `owner_sid` are valid SID pointers.
        unsafe {
            if EqualSid(sid, token.user_sid()) != 0 || EqualSid(sid, token.owner_sid()) != 0 {
                return true;
            }
        }
        // Allow SYSTEM (S-1-5-18) and Builtin Administrators (S-1-5-32-544), analogous to root on Unix.
        CurrentToken::sid_string(sid)
            .is_ok_and(|s| matches!(s.as_str(), "S-1-5-18" | "S-1-5-32-544"))
    }

    fn create_private_dir(dir: &Path, user_sid_str: &str) -> io::Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Protected DACL granting full control only to the current user (and setting explicit owner).
        let sddl = wide(OsStr::new(&format!("O:{user_sid_str}D:P(A;OICI;GA;;;{user_sid_str})")));
        let path_w = wide(dir.as_os_str());
        // SAFETY: valid NUL-terminated UTF-16 strings; security descriptor freed after CreateDirectoryW.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let ok = CreateDirectoryW(path_w.as_ptr(), &sa);
            let err = GetLastError();
            LocalFree(sd);
            if ok == 0 && err != ERROR_ALREADY_EXISTS {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        Ok(())
    }

    fn verify_private_dir(dir: &Path, token: &CurrentToken) -> io::Result<bool> {
        let path_w = wide(dir.as_os_str());
        // SAFETY: path_w is NUL-terminated UTF-16; security descriptor is freed before returning.
        unsafe {
            let attrs = GetFileAttributesW(path_w.as_ptr());
            if attrs == INVALID_FILE_ATTRIBUTES
                || attrs & FILE_ATTRIBUTE_DIRECTORY == 0
                || attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Ok(false);
            }
            let mut owner: PSID = null_mut();
            let mut dacl: *mut ACL = null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            let status = GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            let private = is_trusted_sid(owner, token) && dacl_is_private(dacl, token);
            LocalFree(sd);
            Ok(private)
        }
    }

    unsafe fn dacl_is_private(dacl: *mut ACL, token: &CurrentToken) -> bool {
        // A NULL DACL grants unrestricted access to everyone.
        if dacl.is_null() {
            return false;
        }
        // SAFETY: caller ensures `dacl` points to a valid Windows ACL from GetNamedSecurityInfoW.
        unsafe {
            let mut size_info: ACL_SIZE_INFORMATION = std::mem::zeroed();
            let ok = GetAclInformation(
                dacl,
                (&raw mut size_info).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            );
            if ok == 0 {
                return false;
            }
            const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
            const ACCESS_DENIED_ACE_TYPE: u8 = 1;
            for i in 0..size_info.AceCount {
                let mut ace_ptr = null_mut();
                if GetAce(dacl, i, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                    return false;
                }
                let header = &*(ace_ptr as *const ACE_HEADER);
                match header.AceType {
                    ACCESS_ALLOWED_ACE_TYPE => {
                        let allowed = &*(ace_ptr as *const ACCESS_ALLOWED_ACE);
                        let sid = (&raw const allowed.SidStart) as PSID;
                        if !is_trusted_sid(sid, token) {
                            return false;
                        }
                    }
                    ACCESS_DENIED_ACE_TYPE => {}
                    _ => return false,
                }
            }
            true
        }
    }

    pub fn runtime_dir() -> Result<PathBuf> {
        let token = CurrentToken::query().map_err(|e| Error::io("current user", e))?;
        let sid_str = CurrentToken::sid_string(token.user_sid()).map_err(|e| Error::io("user SID", e))?;
        let dir = if let Some(d) = env_path("XDG_RUNTIME_DIR").filter(|d| d.is_dir()) {
            d.join("semadex")
        } else if let Some(d) = env_path("LOCALAPPDATA") {
            d.join("semadex").join("run")
        } else {
            std::env::temp_dir().join(format!("semadex-{sid_str}"))
        };
        create_private_dir(&dir, &sid_str).map_err(|e| Error::io(dir.display(), e))?;
        if !verify_private_dir(&dir, &token).map_err(|e| Error::io(dir.display(), e))? {
            return Err(Error::io(dir.display(), "is not a private folder of this user; remove it"));
        }
        Ok(dir)
    }

    static SHUTDOWN: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

    unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> i32 {
        if matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            let (lock, cv) = SHUTDOWN.get_or_init(|| (Mutex::new(false), Condvar::new()));
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
            return 1;
        }
        0
    }

    pub fn hold_the_end() {
        let _ = SHUTDOWN.get_or_init(|| (Mutex::new(false), Condvar::new()));
        // SAFETY: `ctrl_handler` matches the PHANDLER_ROUTINE ABI.
        unsafe {
            SetConsoleCtrlHandler(Some(ctrl_handler), 1);
        }
    }

    pub fn wait_for_the_end() {
        let (lock, cv) = SHUTDOWN.get_or_init(|| (Mutex::new(false), Condvar::new()));
        let mut ended = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*ended {
            ended = cv.wait(ended).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_recognize_unix_and_windows_paths() {
        assert!(has_drive_prefix("C:\\work\\a.rs"));
        assert!(has_drive_prefix("c:/work/a.rs"));
        assert!(!has_drive_prefix("foo:12"));
        assert!(is_absolute_any("/app/main.py"));
        assert!(is_absolute_any(r"C:\app\main.py"));
        assert!(is_absolute_any(r"\\server\share\main.py"));
        assert!(!is_absolute_any("src/main.py"));
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }
}
