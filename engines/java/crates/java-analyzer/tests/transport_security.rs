#![cfg(unix)]
//! 真实进程级安全回归：默认 socket 位于当前用户独占的 0700 目录，socket/锁文件只允许本人
//! 访问；不安全的目录或符号链接路径会被拒绝，且不会创建 daemon/socket。

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_java-analyzer")
}

/// 名字要短：macOS 的 socket 路径最多 103 字节，默认路径还要加上缓存目录。
/// 测试并行执行，用计数区分；时钟的精度不够，两个测试可能取到同一个时间。
fn test_dir() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = PathBuf::from(format!(
        "/tmp/ja-sec-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // 失败的测试会留下目录，进程号可能重复
    let _ = fs::remove_dir_all(&path);
    fs::create_dir(&path).expect("创建测试目录");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("设置测试目录权限");
    path
}

fn wait_until(timeout: Duration, interval: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(interval);
    }
}

fn run_shared_with_socket(socket: &Path, cwd: &Path) -> Output {
    Command::new(binary())
        .arg("--shared")
        .env("JAVA_ANALYZER_SOCKET", socket)
        .env("JAVA_ANALYZER_IDLE_TIMEOUT_MS", "1000")
        .env("LANG", "en_US.UTF-8")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("启动 --shared")
}

#[test]
fn daemon_default_socket_is_private_and_exits_when_idle() {
    let base = test_dir();
    let home = base.join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();

    let cache_dir = if cfg!(target_os = "macos") {
        home.join("Library/Caches/java-analyzer")
    } else {
        home.join(".cache/java-analyzer")
    };
    // 索引缓存先建了这个目录，别人可读：不能妨碍 daemon 启动
    fs::create_dir_all(&cache_dir).unwrap();
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let expected_dir = cache_dir.join("daemon");
    let socket = expected_dir.join(format!("daemon-{}.sock", env!("CARGO_PKG_VERSION")));
    let lock = socket.with_extension("lock");

    // 直接拉起 `--daemon`：它会 double-fork 到后台并被 init/launchd 收养；
    // 父进程只负责立刻返回，所以用 status() 即可，实际 daemon 通过轮询 socket 观察。
    let status = Command::new(binary())
        .arg("--daemon")
        .env_remove("JAVA_ANALYZER_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("JAVA_ANALYZER_IDLE_TIMEOUT_MS", "900")
        .current_dir(&base)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("启动 --daemon");
    assert!(status.success(), "--daemon 的引导进程应正常退出");

    // daemon 建好 socket 之后才收紧它的权限，两步之间也能看到它；目录是 0700，别人始终进不来
    let ready = || fs::symlink_metadata(&socket).is_ok_and(|meta| meta.mode() & 0o777 == 0o600);
    assert!(
        wait_until(TIMEOUT, Duration::from_millis(20), ready) || socket.exists(),
        "未在默认按用户路径 {} 找到 daemon socket",
        socket.display()
    );

    let dir_meta = fs::symlink_metadata(&expected_dir).unwrap();
    assert!(dir_meta.file_type().is_dir());
    assert_eq!(dir_meta.uid(), unsafe { libc::geteuid() });
    assert_eq!(
        dir_meta.mode() & 0o777,
        0o700,
        "daemon 目录必须仅当前用户可访问"
    );

    let sock_meta = fs::symlink_metadata(&socket).unwrap();
    assert!(sock_meta.file_type().is_socket());
    assert_eq!(sock_meta.mode() & 0o777, 0o600, "socket 权限应为 0600");
    let lock_meta = fs::symlink_metadata(&lock).unwrap();
    assert!(lock_meta.file_type().is_file());
    assert_eq!(lock_meta.mode() & 0o777, 0o600, "lock 文件权限应为 0600");

    // 没有客户端时，空闲超时后 daemon 应自行退出并删除 socket。
    assert!(
        wait_until(TIMEOUT, Duration::from_millis(30), || !socket.exists()),
        "daemon 空闲后未删除 socket"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn shared_daemon_rejects_world_accessible_socket_directory() {
    let base = test_dir();
    let open = base.join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
    let socket = open.join("daemon.sock");

    let output = run_shared_with_socket(&socket, &base);
    assert!(
        !output.status.success(),
        "0755 目录不应被接受: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("0700") || stderr.contains("private"),
        "错误信息应说明目录权限要求: {stderr}"
    );
    assert!(!socket.exists());
    assert!(!socket.with_extension("lock").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn shared_daemon_rejects_symlinked_socket_directory() {
    let base = test_dir();
    let target = base.join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let socket = link.join("daemon.sock");

    let output = run_shared_with_socket(&socket, &base);
    assert!(!output.status.success(), "符号链接目录不应被接受");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("symlink") || stderr.contains("not a directory"),
        "错误信息应说明路径不能是符号链接: {stderr}"
    );
    assert!(!target.join("daemon.sock").exists());
    let _ = fs::remove_dir_all(&base);
}
