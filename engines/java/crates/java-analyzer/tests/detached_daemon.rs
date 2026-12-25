//! 真实进程级回归：`--shared` 窗口只做 proxy，分析进程是脱离窗口的独立 `--daemon`（Unix 上
//! setsid + double-fork，Windows 上经中间进程启动），不随某个窗口的进程组/进程树被杀；
//! 最后一个窗口断开后按空闲超时退出。
//!
//! 这些行为是进程边界上的保证，单测里的内存 `SharedDaemon` 覆盖不到，所以在独立测试
//! 二进制里用真实子进程和临时 socket 验证。

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Windows 上查询进程要启动 PowerShell，一次可能要几秒，空闲时间得比它长。
const IDLE_MS: u64 = if cfg!(windows) { 10_000 } else { 2500 };
const TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 40 } else { 15 });

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_java-analyzer")
}

fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
            );
        }
    }
    let len = content_length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// 一个真实启动的 `--shared` 窗口进程（stdio 上的 LSP 客户端）。
struct LspProxy {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next_id: i64,
}

impl LspProxy {
    fn spawn(socket: &Path, cwd: &Path) -> Self {
        Self::spawn_configured(cwd, |cmd| {
            cmd.env("JAVA_ANALYZER_SOCKET", socket);
            cmd.env("JAVA_ANALYZER_IDLE_TIMEOUT_MS", IDLE_MS.to_string());
        })
    }

    fn spawn_configured(cwd: &Path, configure: impl FnOnce(&mut Command)) -> Self {
        let mut cmd = Command::new(binary());
        cmd.arg("--shared");
        configure(&mut cmd);
        // 每个窗口一个进程组，模拟编辑器按进程组/进程树清理窗口进程。
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("启动 --shared proxy");
        let stdin = child.stdin.take().expect("proxy stdin");
        let stdout = child.stdout.take().expect("proxy stdout");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(message)) = read_message(&mut reader) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            rx,
            next_id: 1,
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("proxy 仍在运行").id()
    }

    fn send(&mut self, message: &Value) {
        write_message(self.stdin.as_mut().expect("proxy stdin"), message)
            .expect("写入 proxy stdin");
    }

    fn request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn wait_response_message(&mut self, id: i64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .rx
                .recv_timeout(remaining)
                .unwrap_or_else(|err| panic!("等待响应 id={id} 失败: {err}"));
            if message.get("id").and_then(Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    fn wait_response(&mut self, id: i64, timeout: Duration) -> Value {
        let message = self.wait_response_message(id, timeout);
        assert!(
            message.get("error").is_none(),
            "响应 id={id} 带错误: {message}"
        );
        message
    }

    fn initialize(&mut self) {
        let id = self.request(
            "initialize",
            json!({
                "capabilities": {},
                "clientInfo": { "name": "detached-daemon-test" },
            }),
        );
        let response = self.wait_response(id, TIMEOUT);
        assert!(
            response.pointer("/result/capabilities").is_some(),
            "initialize 响应缺 capabilities: {response}"
        );
        self.notify("initialized", json!({}));
    }

    /// 发一个 `workspace/symbol` 请求并等待结果，确认这个窗口仍在被服务。
    ///
    /// 后台项目加载或编辑导致 VFS 变化时，服务端按协议用 `ContentModified` 取消
    /// 进行中的请求，客户端重发即可；等待项目就绪阶段这里按同一约定重试。
    fn workspace_symbols(&mut self) -> Value {
        for _ in 0..40 {
            let id = self.request("workspace/symbol", json!({ "query": "" }));
            let message = self.wait_response_message(id, TIMEOUT);
            match message.get("error") {
                None => return message,
                Some(err)
                    if err.get("code").and_then(Value::as_i64)
                        == Some(lsp_server::ErrorCode::ContentModified as i64) =>
                {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Some(_) => panic!("工作区符号请求 id={id} 带错误: {message}"),
            }
        }
        panic!("workspace/symbol 反复被 ContentModified 取消");
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(child) = self.child.as_mut() else {
                panic!("proxy 已经被回收");
            };
            if let Some(status) = child.try_wait().expect("try_wait proxy") {
                self.child = None;
                self.stdin = None;
                return status;
            }
            if Instant::now() >= deadline {
                panic!("等待 proxy 自行退出超时");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn shutdown_and_wait(mut self) {
        let id = self.request("shutdown", Value::Null);
        self.wait_response(id, TIMEOUT);
        self.notify("exit", Value::Null);
        let status = self.wait_exit(TIMEOUT);
        assert!(status.success(), "proxy 收到 exit 后异常退出: {status}");
    }

    /// 模拟编辑器直接杀掉该窗口的整个进程组（Windows 上是进程树）。
    fn kill_window(&mut self) {
        kill_tree(self.pid());
        let status = self.wait_exit(TIMEOUT);
        assert!(!status.success(), "被强杀的进程不应正常退出: {status}");
        // daemon 不能还拿着窗口的标准输出，否则编辑器等不到 EOF
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(remaining) {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("窗口退出后它的标准输出没有关闭"),
            }
        }
    }
}

impl Drop for LspProxy {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Debug, Clone)]
struct ProcRow {
    pid: u32,
    ppid: u32,
    #[cfg(unix)]
    pgid: u32,
    command: String,
}

#[cfg(unix)]
fn ps_rows() -> Vec<ProcRow> {
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,command="])
        .output()
        .expect("执行 ps");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let pgid = fields.next()?.parse().ok()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            Some(ProcRow {
                pid,
                ppid,
                pgid,
                command,
            })
        })
        .collect()
}

#[cfg(windows)]
fn ps_rows() -> Vec<ProcRow> {
    let script = "Get-CimInstance Win32_Process -Filter \"Name='java-analyzer.exe'\" | \
                  ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId) $($_.CommandLine)\" }";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .expect("执行 powershell");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            // 命令行里的程序路径带引号
            let command = fields.collect::<Vec<_>>().join(" ").replace('"', "");
            Some(ProcRow { pid, ppid, command })
        })
        .collect()
}

/// 按进程组（Windows 上按进程树，和编辑器执行的 `taskkill /T /F` 一样）强杀窗口。
#[cfg(unix)]
fn kill_tree(pid: u32) {
    // SAFETY: 负 pid 表示向该进程组发信号；测试里每个 proxy 都被放进独立进程组。
    let rc = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    let err = io::Error::last_os_error();
    assert_eq!(rc, 0, "kill(-{pid}, SIGKILL) 失败: {err}");
}

#[cfg(windows)]
fn kill_tree(pid: u32) {
    taskkill(&["/T", "/F", "/PID", &pid.to_string()]);
}

#[cfg(windows)]
fn taskkill(args: &[&str]) {
    let output = Command::new("taskkill").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "taskkill {args:?} 失败: {output:?}"
    );
}

/// 只强杀 daemon 自己。
fn kill_daemon(pid: u32) {
    // SAFETY: SIGKILL 仅发给本测试确认的 daemon pid。
    #[cfg(unix)]
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    #[cfg(windows)]
    taskkill(&["/F", "/PID", &pid.to_string()]);
}

/// daemon 的端点还在不在：Unix 上是 socket 文件，Windows 上是由这个路径换成的管道名。
#[cfg(unix)]
fn endpoint_exists(socket: &Path) -> bool {
    socket.exists()
}

#[cfg(windows)]
fn endpoint_exists(socket: &Path) -> bool {
    let name = socket.to_string_lossy().replace(['\\', '/', ':'], "-");
    let name = format!("java-analyzer-{name}");
    std::fs::read_dir(r"\\.\pipe\")
        .expect("列出命名管道")
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy() == name)
}

/// 只匹配本测试二进制启动的 `--daemon` 进程，避免命中其它 java-analyzer 或 shell。
fn test_daemons() -> Vec<ProcRow> {
    let prefix = format!("{} ", binary());
    ps_rows()
        .into_iter()
        .filter(|row| {
            row.command.starts_with(&prefix) && row.command.trim_end().ends_with(" --daemon")
        })
        .collect()
}

#[cfg(unix)]
fn proc_by_pid(pid: u32) -> Option<ProcRow> {
    ps_rows().into_iter().find(|row| row.pid == pid)
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .output()
        .expect("执行 tasklist");
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 只检查进程是否存在与权限。
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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
        thread::sleep(interval);
    }
}

fn wait_single_daemon() -> ProcRow {
    let mut found = None;
    let ok = wait_until(TIMEOUT, Duration::from_millis(20), || {
        let daemons = test_daemons();
        if daemons.len() == 1 {
            found = daemons.into_iter().next();
            true
        } else {
            false
        }
    });
    assert!(ok, "期望恰好一个 --daemon 进程，实际: {:?}", test_daemons());
    found.expect("刚找到的 daemon")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        // macOS 的 temp_dir() 是 /var/folders/... 很长，socket 路径会超过 SUN_LEN；
        // 这里显式用 /tmp，同时保持唯一目录便于清理。
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let path = base.join(format!(
            "java-analyzer-detached-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        // daemon 只接受仅当前用户可访问的 0700 目录。
        #[cfg(unix)]
        std::fs::set_permissions(
            &path,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .expect("设置临时目录权限");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn detached_daemon_survives_window_group_kill_and_exits_when_idle() {
    let dir = TempDir::new();
    let project = dir.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let socket = dir.0.join("daemon.sock");

    // 1. 第一个窗口启动后，实际分析进程是独立 daemon，不在窗口的进程树/进程组/会话里。
    let mut first = LspProxy::spawn(&socket, &project);
    first.initialize();
    let daemon = wait_single_daemon();
    let daemon_pid = daemon.pid;
    assert_ne!(daemon_pid, first.pid(), "daemon 不能是窗口 proxy 自己");
    assert_ne!(daemon.ppid, first.pid(), "daemon 必须脱离窗口的父子进程树");
    assert!(!pid_alive(daemon.ppid) || cfg!(unix), "中间进程应已退出");
    #[cfg(unix)]
    {
        let first_row = proc_by_pid(first.pid()).expect("第一个 proxy 进程");
        assert_ne!(daemon.pgid, first_row.pgid, "daemon 不能留在窗口的进程组");
        // SAFETY: 查询会话 id。
        let daemon_sid = unsafe { libc::getsid(daemon_pid as i32) } as u32;
        let proxy_sid = unsafe { libc::getsid(first_row.pid as i32) } as u32;
        assert!(
            daemon_sid > 0 && daemon_sid != proxy_sid,
            "daemon 应在独立会话: daemon={daemon_sid} proxy={proxy_sid}"
        );
        assert_eq!(
            daemon_sid, daemon.pgid,
            "setsid 后会话号应等于 daemon 的进程组号"
        );
    }
    assert!(endpoint_exists(&socket), "daemon 应监听测试指定的端点");

    // 2. 第二个窗口接入同一个 daemon，不会再多起一个分析进程；各自关闭互不影响。
    let mut second = LspProxy::spawn(&socket, &project);
    second.initialize();
    assert_eq!(test_daemons().len(), 1, "第二个窗口必须复用已有 daemon");
    assert_eq!(test_daemons()[0].pid, daemon_pid);
    first.workspace_symbols();
    second.workspace_symbols();
    second.shutdown_and_wait();
    assert!(
        pid_alive(daemon_pid),
        "一个窗口正常 shutdown 后 daemon 应继续运行"
    );
    assert_eq!(test_daemons().len(), 1);
    first.workspace_symbols();

    // 3. 模拟编辑器关掉第一个窗口：杀掉该窗口整个进程组。daemon 必须存活并能被新窗口接回。
    first.kill_window();
    assert!(
        pid_alive(daemon_pid),
        "第一个窗口进程组被杀后独立 daemon 必须存活"
    );
    assert_eq!(test_daemons().len(), 1);
    let mut third = LspProxy::spawn(&socket, &project);
    third.initialize();
    assert_eq!(test_daemons().len(), 1);
    assert_eq!(
        test_daemons()[0].pid,
        daemon_pid,
        "新窗口应连回原来的 daemon，而不是重启空的"
    );
    third.workspace_symbols();

    // 4. 最后一个窗口断开后不立即退出；等空闲超时才退出并清理 socket。
    let idle_start = Instant::now();
    third.shutdown_and_wait();
    assert!(
        pid_alive(daemon_pid),
        "还有空闲保留期，daemon 不应在最后一个窗口断开时立刻死亡"
    );
    assert!(endpoint_exists(&socket), "空闲保留期内 socket 应保持可重连");
    let gone = wait_until(
        Duration::from_millis(IDLE_MS + 6000),
        Duration::from_millis(50),
        || !pid_alive(daemon_pid),
    );
    let elapsed = idle_start.elapsed();
    assert!(gone, "空闲超时后 daemon 仍未退出");
    assert!(
        elapsed >= Duration::from_millis(IDLE_MS - 200),
        "daemon 退出过早（{elapsed:?}），最后一个窗口断开后应保留至少 ~{IDLE_MS}ms"
    );
    assert!(!endpoint_exists(&socket), "daemon 退出后应删除 socket 文件");
    assert!(wait_until(
        Duration::from_secs(2),
        Duration::from_millis(20),
        || test_daemons().is_empty()
    ));

    // 4b. 空闲正常退出后立即拉起新窗口：锁和 socket 已释放，应能马上启动新的 daemon。
    let mut revived = LspProxy::spawn(&socket, &project);
    revived.initialize();
    let revived_daemon = wait_single_daemon();
    assert_ne!(revived_daemon.pid, daemon_pid);
    revived.workspace_symbols();
    revived.shutdown_and_wait();
    assert!(wait_until(
        Duration::from_millis(IDLE_MS + 6000),
        Duration::from_millis(50),
        || !pid_alive(revived_daemon.pid)
    ));
    assert!(!endpoint_exists(&socket));

    // 5. daemon 被强杀留下残留 socket：旧 proxy 应自行退出；新窗口能清掉残留并拉起新的 daemon。
    let mut victim = LspProxy::spawn(&socket, &project);
    victim.initialize();
    let old_daemon = wait_single_daemon();
    assert_ne!(old_daemon.pid, revived_daemon.pid);
    kill_daemon(old_daemon.pid);
    assert!(wait_until(
        Duration::from_secs(3),
        Duration::from_millis(20),
        || !pid_alive(old_daemon.pid)
    ));
    #[cfg(unix)]
    assert!(
        socket.exists(),
        "SIGKILL 不会执行 SocketGuard，socket 应残留"
    );
    let victim_status = victim.wait_exit(Duration::from_secs(5));
    assert!(
        victim_status.success(),
        "daemon 断开后 proxy 应自行退出: {victim_status}"
    );

    let mut recovered = LspProxy::spawn(&socket, &project);
    recovered.initialize();
    let new_daemon = wait_single_daemon();
    assert_ne!(
        new_daemon.pid, old_daemon.pid,
        "残留 socket 场景应拉起新的 daemon"
    );
    recovered.workspace_symbols();
    recovered.shutdown_and_wait();
    assert!(wait_until(
        Duration::from_millis(IDLE_MS + 6000),
        Duration::from_millis(50),
        || !pid_alive(new_daemon.pid)
    ));
    assert!(!endpoint_exists(&socket));

    // 6. 两个窗口同时冷启动：竞争锁失败的一方看到已有 daemon 后立即退出，不能留一个阻塞的 daemon。
    let mut left = LspProxy::spawn(&socket, &project);
    let mut right = LspProxy::spawn(&socket, &project);
    left.initialize();
    right.initialize();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            test_daemons().len() == 1
        }),
        "并发冷启动后应只剩一个 daemon，实际: {:?}",
        test_daemons()
    );
    let shared_pid = test_daemons()[0].pid;
    left.workspace_symbols();
    right.workspace_symbols();
    left.shutdown_and_wait();
    assert!(
        pid_alive(shared_pid),
        "一个窗口关闭后 daemon 应继续服务另一个窗口"
    );
    right.workspace_symbols();
    right.shutdown_and_wait();
    assert!(
        wait_until(
            Duration::from_millis(IDLE_MS + 6000),
            Duration::from_millis(50),
            || !pid_alive(shared_pid)
        ),
        "最后一个窗口断开且空闲超时后 daemon 应退出"
    );
    assert!(!endpoint_exists(&socket));
    #[cfg(unix)]
    assert!(
        socket.with_extension("lock").exists(),
        "lock 文件保留属正常，进程退出后 flock 自动释放"
    );
}
