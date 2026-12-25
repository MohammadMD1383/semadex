//! Unix 平台实现：用户私有目录里的 Unix domain socket、`flock` 实例锁和
//! `setsid` + 二次 fork 的脱离进程启动。
//!
//! 符号与接口说明见 `platform/mod.rs`；`transport` 只操作 `Stream` / `Listener`。

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io;
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::{Listener, Stream};

/// 共享 daemon 的 Unix socket 端点。
#[derive(Debug, Clone)]
pub struct Endpoint(PathBuf);

struct UnixStream(StdUnixStream);

impl io::Read for UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Write for UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Stream for UnixStream {
    fn try_clone(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(Self(self.0.try_clone()?)))
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }
}

struct UnixListener(StdUnixListener);

impl Listener for UnixListener {
    fn accept(&self) -> io::Result<Box<dyn Stream>> {
        let (stream, _) = self.0.accept()?;
        Ok(Box::new(UnixStream(stream)))
    }
}

/// socket 路径。
///
/// 默认放在当前用户私有的运行时目录：优先 `$XDG_RUNTIME_DIR/java-analyzer/`，
/// 否则用户缓存目录（macOS 为 `~/Library/Caches`）下的 `java-analyzer/daemon/`。缓存目录下的
/// `java-analyzer/` 本身还放着索引缓存，普通模式按 umask 建它，权限通常是 0755，不能直接用。
/// 文件名带版本号：不同编辑器自带的版本可能不同，新版本的窗口不能连到旧版本的 daemon。
/// 该目录必须属于当前用户且只允许本人访问（0700），否则拒绝使用，避免多用户
/// 机器上被其它用户抢先占用或读到连接。
/// 测试或多实例隔离可用 `JAVA_ANALYZER_SOCKET` 覆盖；覆盖路径的父目录同样校验。
pub fn endpoint() -> io::Result<Endpoint> {
    if let Some(path) = std::env::var_os("JAVA_ANALYZER_SOCKET") {
        if !path.is_empty() {
            let path = PathBuf::from(path);
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            ensure_private_dir(parent)?;
            return Ok(Endpoint(path));
        }
    }
    let dir = default_daemon_dir()?;
    ensure_private_dir(&dir)?;
    Ok(Endpoint(dir.join(concat!(
        "daemon-",
        env!("CARGO_PKG_VERSION"),
        ".sock"
    ))))
}

fn default_daemon_dir() -> io::Result<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        let runtime = PathBuf::from(runtime);
        if validate_private_dir(&runtime).is_ok() {
            return Ok(runtime.join("java-analyzer"));
        }
        tracing::warn!(
            "XDG_RUNTIME_DIR={} 不属于当前用户或权限不安全，改用用户缓存目录",
            runtime.display()
        );
    }
    let cache = dirs::cache_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot locate the current user's cache directory",
        )
    })?;
    Ok(cache.join("java-analyzer").join("daemon"))
}

/// 确保 `dir` 存在且是当前用户独占的 0700 目录（不跟随符号链接）。
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(_) => validate_private_dir(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            // 上一行的 mode 会被 umask 掉低位，这里再显式收紧到 0700。
            fs::set_permissions(dir, Permissions::from_mode(0o700))?;
            validate_private_dir(dir)
        }
        Err(err) => Err(err),
    }
}

fn validate_private_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory (or is a symlink); refusing to use it",
                dir.display()
            ),
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is owned by uid {}, not the current user (uid {euid})",
                dir.display(),
                meta.uid()
            ),
        ));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has mode {mode:o}; it must be private to the current user (0700)",
                dir.display()
            ),
        ));
    }
    if mode & 0o700 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has mode {mode:o}; the current user needs read/write/search access",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// 进程退出时删掉 socket 文件，避免留下连不上的残骸。
pub struct SocketGuard(pub Endpoint);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let path = &self.0 .0;
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// 立刻尝试连接一次；没有 daemon 时用于避免白等重试。
pub fn connect_once(endpoint: &Endpoint) -> io::Result<Box<dyn Stream>> {
    StdUnixStream::connect(&endpoint.0)
        .map(|stream| Box::new(UnixStream(stream)) as Box<dyn Stream>)
}

/// daemon 已经起来、但还没开始 accept 时，连接会得到 ECONNREFUSED；
/// 在竞态窗口里多试几次。
pub fn connect_retry(endpoint: &Endpoint) -> io::Result<Box<dyn Stream>> {
    let mut last = None;
    for _ in 0..120 {
        match StdUnixStream::connect(&endpoint.0) {
            Ok(stream) => return Ok(Box::new(UnixStream(stream))),
            Err(err) => last = Some(err),
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(last
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "java-analyzer daemon socket")))
}

/// 持有 daemon 实例锁；在 daemon 退出前必须一直保留，否则 `flock` 会提前释放。
pub struct InstanceLock {
    _file: std::fs::File,
}

/// 已有 daemon 时返回 `None`；否则清理残留 socket 并绑定一个新的监听 socket。
///
/// 用同目录下的 `.lock` 文件加 `flock`，避免多个窗口同时拉起 daemon 时互相删掉
/// 对方刚绑定的 socket。socket 与锁文件都只允许当前用户访问，目录必须是当前
/// 用户独占的 0700 目录；遇到非 socket 的同名文件会拒绝替换。
pub fn bind_daemon(endpoint: &Endpoint) -> io::Result<Option<(Box<dyn Listener>, InstanceLock)>> {
    let path = &endpoint.0;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    let lock_path = path.with_extension("lock");
    let lock = open_private_lock_file(&lock_path)?;
    // 用非阻塞加锁并在等待期间探测 socket：多个窗口同时拉起 daemon 时，
    // 输家看到已有 daemon 就立刻退出，不能一直阻塞到赢家空闲退出。
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != io::ErrorKind::WouldBlock {
            return Err(err);
        }
        // 另一个 daemon 正持有锁；它若已经在监听就直接复用，绝不删它的 socket。
        if StdUnixStream::connect(path).is_ok() {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
    // 再探一次：可能另一个 daemon 刚拿到锁并绑定好了 socket
    if StdUnixStream::connect(path).is_ok() {
        return Ok(None);
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} exists and is not a socket; refusing to replace it",
                        path.display()
                    ),
                ));
            }
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} is owned by uid {}, not the current user (uid {euid})",
                        path.display(),
                        meta.uid()
                    ),
                ));
            }
            fs::remove_file(path)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = StdUnixListener::bind(path)?;
    if let Err(err) = fs::set_permissions(path, Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(Some((
        Box::new(UnixListener(listener)),
        InstanceLock { _file: lock },
    )))
}

fn open_private_lock_file(lock_path: &Path) -> io::Result<std::fs::File> {
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path)?;
    let meta = lock.metadata()?;
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a regular file", lock_path.display()),
        ));
    }
    if meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is owned by uid {}, not the current user (uid {euid})",
                lock_path.display(),
                meta.uid()
            ),
        ));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} has mode {mode:o}; it must not be accessible by other users (0600)",
                lock_path.display()
            ),
        ));
    }
    if mode != 0o600 {
        lock.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(lock)
}

/// 拉起一个完全脱离当前窗口进程组/会话的独立 daemon 进程。
///
/// `setsid` 让 daemon 不随窗口退出（编辑器关窗口时会向窗口的进程组发信号），
/// stdin/stdout/stderr 都重定向到 `/dev/null`，不占用窗口的 LSP 管道。
pub fn spawn_detached_daemon() -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(anyhow::Error::from)?;
    let mut cmd = Command::new(exe);
    cmd.arg("--daemon");
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    // SAFETY: `setsid` 是 async-signal-safe 的，在 fork 后 exec 前调用；
    // 失败时返回错误，子进程不会执行。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // 由后台线程回收；daemon 正常会存活到窗口全部退出之后
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// 让 `--daemon` 进程本身脱离窗口的进程树：必要时建新会话，再 fork 一次交给
/// init/launchd 收养，父进程立即退出。这样即使编辑器按父子关系杀进程树，daemon
/// 也能存活。
pub fn prepare_daemon_process() -> anyhow::Result<()> {
    // SAFETY: getsid/setsid/fork 均在单线程启动早期调用；fork 后子进程直接返回
    // 继续跑 daemon，父进程立即 `_exit(0)`，不执行任何需要刷新缓冲区的操作。
    unsafe {
        if libc::getsid(0) != libc::getpid() && libc::setsid() == -1 {
            return Err(io::Error::last_os_error().into());
        }
        match libc::fork() {
            -1 => return Err(io::Error::last_os_error().into()),
            0 => {}
            _ => libc::_exit(0),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(mode: u32) -> Self {
            let path = PathBuf::from(format!(
                "/tmp/java-analyzer-transport-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bind_err(endpoint: &Endpoint) -> io::Error {
        match bind_daemon(endpoint) {
            Ok(_) => panic!("expected bind_daemon to fail"),
            Err(err) => err,
        }
    }

    #[test]
    fn bind_daemon_creates_private_socket_and_lock() {
        let dir = TestDir::new(0o700);
        let path = dir.0.join("daemon.sock");
        let endpoint = Endpoint(path.clone());
        let (listener, lock) = bind_daemon(&endpoint).unwrap().expect("should bind");
        drop(listener);
        drop(lock);

        let sock_meta = fs::symlink_metadata(&path).unwrap();
        assert!(sock_meta.file_type().is_socket());
        assert_eq!(sock_meta.mode() & 0o777, 0o600);
        assert_eq!(sock_meta.uid(), unsafe { libc::geteuid() });

        let lock_meta = fs::symlink_metadata(path.with_extension("lock")).unwrap();
        assert!(lock_meta.file_type().is_file());
        assert_eq!(lock_meta.mode() & 0o777, 0o600);
    }

    #[test]
    fn bind_daemon_rejects_insecure_parent_directory() {
        let dir = TestDir::new(0o755);
        let path = dir.0.join("daemon.sock");
        let endpoint = Endpoint(path.clone());
        let err = bind_err(&endpoint);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(!path.exists());
        assert!(!path.with_extension("lock").exists());
    }

    #[test]
    fn bind_daemon_refuses_non_socket_at_socket_path() {
        let dir = TestDir::new(0o700);
        let path = dir.0.join("daemon.sock");
        fs::write(&path, "keep me").unwrap();
        let endpoint = Endpoint(path.clone());
        let err = bind_err(&endpoint);
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep me");
    }

    #[test]
    fn bind_daemon_refuses_symlink_at_socket_path() {
        let dir = TestDir::new(0o700);
        let target = dir.0.join("target");
        fs::write(&target, "keep me").unwrap();
        let path = dir.0.join("daemon.sock");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let endpoint = Endpoint(path.clone());
        let err = bind_err(&endpoint);
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep me");
    }

    #[test]
    fn bind_daemon_rejects_insecure_lock_file() {
        let dir = TestDir::new(0o700);
        let path = dir.0.join("daemon.sock");
        let lock = path.with_extension("lock");
        fs::write(&lock, "").unwrap();
        fs::set_permissions(&lock, Permissions::from_mode(0o644)).unwrap();
        let endpoint = Endpoint(path.clone());
        let err = bind_err(&endpoint);
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        assert!(!path.exists());
    }

    #[test]
    fn bind_daemon_rejects_symlink_lock_file() {
        let dir = TestDir::new(0o700);
        let path = dir.0.join("daemon.sock");
        let target = dir.0.join("target.lock");
        std::os::unix::fs::symlink(&target, path.with_extension("lock")).unwrap();
        let endpoint = Endpoint(path.clone());
        let err = bind_err(&endpoint);
        let is_eloop = err.raw_os_error() == Some(libc::ELOOP);
        assert!(
            is_eloop
                || matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
                ),
            "{err}"
        );
        assert!(!target.exists());
        assert!(!path.exists());
    }

    #[test]
    fn bind_daemon_replaces_stale_socket() {
        let dir = TestDir::new(0o700);
        let path = dir.0.join("daemon.sock");
        let endpoint = Endpoint(path.clone());
        let (listener, lock) = bind_daemon(&endpoint).unwrap().expect("first bind");
        drop(listener);
        drop(lock);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());

        let (listener, lock) = bind_daemon(&endpoint)
            .unwrap()
            .expect("rebind stale socket");
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
        drop(listener);
        drop(lock);
    }

    #[test]
    fn private_dir_validation_rejects_symlink_and_insecure_modes() {
        let dir = TestDir::new(0o700);
        let symlink = dir.0.join("link");
        std::os::unix::fs::symlink(&dir.0, &symlink).unwrap();
        assert!(validate_private_dir(&symlink).is_err());
        let open = dir.0.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, Permissions::from_mode(0o750)).unwrap();
        assert!(validate_private_dir(&open).is_err());
    }
}
