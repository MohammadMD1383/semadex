//! Windows 平台实现：只允许当前用户访问的命名管道，和经中间进程脱离进程树的 daemon 启动。
//!
//! 符号与接口说明见 `platform/mod.rs`；`transport` 只操作 `Stream` / `Listener`。

use std::fs::OpenOptions;
use std::io;
use std::net::Shutdown;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    LocalFree, SetHandleInformation, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::{Listener, Stream};

const PIPE_PREFIX: &str = r"\\.\pipe\";
const PIPE_BUFFER: u32 = 64 * 1024;

/// 共享 daemon 的命名管道的完整名字。
#[derive(Debug, Clone)]
pub struct Endpoint(String);

impl Endpoint {
    fn wide(&self) -> Vec<u16> {
        std::ffi::OsStr::new(&self.0)
            .encode_wide()
            .chain([0])
            .collect()
    }
}

/// 管道的名字。
///
/// 默认带上版本号和当前用户的 SID：各用户、各版本各用一个 daemon。`JAVA_ANALYZER_SOCKET` 可以
/// 覆盖，写完整的管道名，或者任意字符串（例如文件路径），后者换成一个合法的管道名。
pub fn endpoint() -> io::Result<Endpoint> {
    if let Some(name) = std::env::var_os("JAVA_ANALYZER_SOCKET").filter(|name| !name.is_empty()) {
        let name = name.to_string_lossy();
        if name.starts_with(PIPE_PREFIX) {
            return Ok(Endpoint(name.into_owned()));
        }
        let name = name.replace(['\\', '/', ':'], "-");
        return Ok(Endpoint(format!("{PIPE_PREFIX}java-analyzer-{name}")));
    }
    let sid = CurrentUser::query()?.sid_string()?;
    let version = env!("CARGO_PKG_VERSION");
    Ok(Endpoint(format!(
        "{PIPE_PREFIX}java-analyzer-{version}-{sid}"
    )))
}

/// 当前用户的 SID。`TOKEN_USER` 里的指针指向同一块缓冲区，所以缓冲区放在堆上，不随值移动。
struct CurrentUser(Box<[u64; 32]>);

impl CurrentUser {
    fn query() -> io::Result<CurrentUser> {
        let mut buffer = Box::new([0u64; 32]);
        // SAFETY: 句柄取得后立即交给 `OwnedHandle`；缓冲区按 8 字节对齐，长度如实传入。
        unsafe {
            let mut token: HANDLE = null_mut();
            check(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY,
                &mut token,
            ))?;
            let token = OwnedHandle::from_raw_handle(token as RawHandle);
            let mut written = 0;
            check(GetTokenInformation(
                raw(&token),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&*buffer) as u32,
                &mut written,
            ))?;
        }
        Ok(CurrentUser(buffer))
    }

    fn sid(&self) -> PSID {
        // SAFETY: `query` 成功时缓冲区开头是一个 `TOKEN_USER`。
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn sid_string(&self) -> io::Result<String> {
        // SAFETY: 成功时返回以 0 结尾、由 `LocalFree` 释放的字符串。
        unsafe {
            let mut text = null_mut();
            check(ConvertSidToStringSidW(self.sid(), &mut text))?;
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast());
            Ok(sid)
        }
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle() as HANDLE
}

fn check(ok: BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn is_os_error(err: &io::Error, codes: &[u32]) -> bool {
    err.raw_os_error()
        .is_some_and(|code| codes.contains(&(code as u32)))
}

/// 手动重置、初始未触发的事件。
fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: 参数都是合法的空指针；返回值检查后交给 `OwnedHandle`。
    unsafe {
        let event = CreateEventW(null(), 1, 0, null());
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(event as RawHandle))
    }
}

/// 发起一次 overlapped I/O 并等它结束，返回传输的字节数。`cancel` 触发时取消它。
///
/// 返回时操作一定已经结束，所以 `OVERLAPPED` 和 `start` 用到的缓冲区可以放在调用者的栈上。
fn overlapped(
    handle: &OwnedHandle,
    cancel: Option<&OwnedHandle>,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL,
) -> io::Result<usize> {
    let event = new_event()?;
    // SAFETY: `OVERLAPPED` 全零是合法的初始值；`operation` 活到 `GetOverlappedResult` 等到结束之后。
    unsafe {
        let mut operation: OVERLAPPED = std::mem::zeroed();
        operation.hEvent = raw(&event);
        if start(raw(handle), &mut operation) == 0 {
            let err = io::Error::last_os_error();
            if !is_os_error(&err, &[ERROR_IO_PENDING]) {
                return Err(err);
            }
            if let Some(cancel) = cancel {
                let events = [raw(&event), raw(cancel)];
                if WaitForMultipleObjects(2, events.as_ptr(), 0, INFINITE) != WAIT_OBJECT_0 {
                    CancelIoEx(raw(handle), &operation);
                }
            }
        }
        let mut transferred = 0;
        check(GetOverlappedResult(
            raw(handle),
            &operation,
            &mut transferred,
            1,
        ))?;
        Ok(transferred as usize)
    }
}

struct Pipe {
    handle: OwnedHandle,
    /// 触发后读到 EOF：唤醒另一个线程里挂起的读，两边都放手之后句柄才会关闭
    closed: OwnedHandle,
}

/// 命名管道上的一条连接。
///
/// 管道没有半关闭：`shutdown` 让本端的读立刻结束，两个句柄都释放后整条连接关闭。已经写入的数据
/// 对端仍能读完，之后才读到 EOF。
struct PipeStream(Arc<Pipe>);

impl PipeStream {
    fn new(handle: OwnedHandle) -> io::Result<PipeStream> {
        Ok(PipeStream(Arc::new(Pipe {
            handle,
            closed: new_event()?,
        })))
    }
}

impl io::Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pipe = &*self.0;
        // SAFETY: 句柄有效；等待 0 毫秒只查询状态。
        if unsafe { WaitForSingleObject(raw(&pipe.closed), 0) } == WAIT_OBJECT_0 {
            return Ok(0);
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let result = overlapped(&pipe.handle, Some(&pipe.closed), |handle, operation| {
            // SAFETY: `overlapped` 返回之前 `buf` 一直有效，长度不超过它的大小。
            unsafe { ReadFile(handle, buf.as_mut_ptr(), len, null_mut(), operation) }
        });
        match result {
            Err(err)
                if is_os_error(
                    &err,
                    &[
                        ERROR_BROKEN_PIPE,
                        ERROR_PIPE_NOT_CONNECTED,
                        ERROR_NO_DATA,
                        ERROR_OPERATION_ABORTED,
                    ],
                ) =>
            {
                Ok(0)
            }
            result => result,
        }
    }
}

impl io::Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        overlapped(&self.0.handle, None, |handle, operation| {
            // SAFETY: `overlapped` 返回之前 `buf` 一直有效，长度不超过它的大小。
            unsafe { WriteFile(handle, buf.as_ptr(), len, null_mut(), operation) }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for PipeStream {
    fn try_clone(&self) -> io::Result<Box<dyn Stream>> {
        Ok(Box::new(PipeStream(self.0.clone())))
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        // 只关读方向时读循环已经自己结束；写线程可能还有数据，不动连接
        if matches!(how, Shutdown::Read) {
            return Ok(());
        }
        // SAFETY: 事件句柄有效。
        check(unsafe { SetEvent(raw(&self.0.closed)) })
    }
}

/// 新建管道的一个实例，只允许当前用户访问，拒绝网络上的客户端。
///
/// `first` 要求这个名字还没有人用，否则得到 `ERROR_ACCESS_DENIED`。
fn create_instance(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
    let sid = CurrentUser::query()?.sid_string()?;
    // 所有者写明是用户自己（提升权限的进程默认是管理员组），客户端靠它确认对面是谁
    let descriptor: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})")
        .encode_utf16()
        .chain([0])
        .collect();
    let open_mode = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    // SAFETY: 字符串都以 0 结尾；安全描述符在创建之后释放；返回值检查后交给 `OwnedHandle`。
    unsafe {
        let mut security: PSECURITY_DESCRIPTOR = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1,
            &mut security,
            null_mut(),
        ))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: security,
            bInheritHandle: 0,
        };
        let handle = CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &attributes,
        );
        let err = io::Error::last_os_error();
        LocalFree(security);
        if handle == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        Ok(OwnedHandle::from_raw_handle(handle as RawHandle))
    }
}

struct PipeListener {
    name: Vec<u16>,
    /// 等待下一个客户端的实例。始终留着一个，名字就不会被别的进程占走
    pending: Mutex<OwnedHandle>,
}

impl Listener for PipeListener {
    fn accept(&self) -> io::Result<Box<dyn Stream>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let connected = overlapped(&pending, None, |handle, operation| {
            // SAFETY: 句柄有效；`overlapped` 等到操作结束才返回。
            unsafe { ConnectNamedPipe(handle, operation) }
        });
        match connected {
            Ok(_) => {}
            // 客户端在调用之前就连上了；`ERROR_NO_DATA` 是连上后又断开了，读的时候会得到 EOF
            Err(err) if is_os_error(&err, &[ERROR_PIPE_CONNECTED, ERROR_NO_DATA]) => {}
            Err(err) => return Err(err),
        }
        let next = create_instance(&self.name, false)?;
        let handle = std::mem::replace(&mut *pending, next);
        Ok(Box::new(PipeStream::new(handle)?))
    }
}

/// 管道随进程退出消失，没有要清理的文件。
pub struct SocketGuard(#[allow(dead_code)] pub Endpoint);

/// 管道的第一个实例就是实例锁：名字被占用时别的进程建不出第一个实例。
pub struct InstanceLock;

/// 立刻尝试连接一次；没有 daemon 时用于避免白等重试。
pub fn connect_once(endpoint: &Endpoint) -> io::Result<Box<dyn Stream>> {
    let name = endpoint.wide();
    let mut attempts = 0;
    let file = loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            // 不让管道另一端冒用本用户的身份
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&endpoint.0);
        match opened {
            Ok(file) => break file,
            // daemon 在，只是还没来得及准备好下一个实例
            Err(err) if is_os_error(&err, &[ERROR_PIPE_BUSY]) && attempts < 5 => {
                attempts += 1;
                // SAFETY: 名字以 0 结尾。超时或失败由下一次打开得出结论。
                unsafe { WaitNamedPipeW(name.as_ptr(), 200) };
            }
            Err(err) => return Err(err),
        }
    };
    let handle = OwnedHandle::from(file);
    ensure_own_pipe(&handle)?;
    Ok(Box::new(PipeStream::new(handle)?))
}

/// 管道必须是当前用户建的：别的用户可以抢先用同一个名字建管道，冒充 daemon。
fn ensure_own_pipe(pipe: &OwnedHandle) -> io::Result<()> {
    let user = CurrentUser::query()?;
    // SAFETY: `owner` 指向 `security` 里面，比较完才释放。
    let own = unsafe {
        let mut owner: PSID = null_mut();
        let mut security: PSECURITY_DESCRIPTOR = null_mut();
        let status = GetSecurityInfo(
            raw(pipe),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut security,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let own = !owner.is_null() && EqualSid(owner, user.sid()) != 0;
        LocalFree(security);
        own
    };
    if own {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the java-analyzer daemon pipe belongs to another user; refusing to use it",
        ))
    }
}

/// daemon 刚拉起时还没有管道，多试几次。启动要经过两个进程，等得比 Unix 久一些。
pub fn connect_retry(endpoint: &Endpoint) -> io::Result<Box<dyn Stream>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match connect_once(endpoint) {
            Ok(stream) => return Ok(stream),
            Err(err) if Instant::now() >= deadline => return Err(err),
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// 已有 daemon 时返回 `None`；否则占下管道名并开始监听。
pub fn bind_daemon(endpoint: &Endpoint) -> io::Result<Option<(Box<dyn Listener>, InstanceLock)>> {
    let name = endpoint.wide();
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match create_instance(&name, true) {
            Ok(handle) => {
                let listener = PipeListener {
                    name,
                    pending: Mutex::new(handle),
                };
                return Ok(Some((Box::new(listener), InstanceLock)));
            }
            Err(err) if is_os_error(&err, &[ERROR_ACCESS_DENIED]) => {}
            Err(err) => return Err(err),
        }
        // 名字被占用：是在运行的 daemon 就复用；也可能是刚被杀掉的 daemon，它的客户端还没关句柄
        if connect_once(endpoint).is_ok() || Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// 标记当前进程已经是脱离了窗口的那一个，见 [`prepare_daemon_process`]。
const DETACHED_ENV: &str = "JAVA_ANALYZER_DAEMON_DETACHED";

fn spawn_daemon(configure: impl Fn(&mut Command)) -> io::Result<()> {
    // 标准输入输出是编辑器给的管道，可以被继承：daemon 拿着它们，窗口退出后编辑器就等不到 EOF
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: 只清除继承标志；没有对应句柄时调用失败，不影响结果。
        unsafe { SetHandleInformation(handle as HANDLE, HANDLE_FLAG_INHERIT, 0) };
    }
    let exe = std::env::current_exe()?;
    // 用不显示的控制台，不用 DETACHED_PROCESS：没有控制台时 daemon 运行的 mvn 会弹出窗口
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    let spawn = |flags: u32| {
        let mut cmd = Command::new(&exe);
        cmd.arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        configure(&mut cmd);
        cmd.spawn()
    };
    // 编辑器可能把窗口进程放在关闭时一起结束的作业里；作业不允许脱离时退回普通启动
    spawn(flags | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(flags))?;
    Ok(())
}

/// 拉起独立的 daemon。启动的是中间进程，由它再启动真正的 daemon。
pub fn spawn_detached_daemon() -> anyhow::Result<()> {
    spawn_daemon(|_| {})?;
    Ok(())
}

/// 让 daemon 脱离窗口的进程树：中间进程再启动一次自己后立即退出。`taskkill /T` 按父进程号找
/// 子进程，中间进程不在了就找不到 daemon。
pub fn prepare_daemon_process() -> anyhow::Result<()> {
    if std::env::var_os(DETACHED_ENV).is_some() {
        return Ok(());
    }
    spawn_daemon(|cmd| {
        // 进程的当前目录不能被删除或改名，不要占着窗口的工程目录
        cmd.env(DETACHED_ENV, "1").current_dir(std::env::temp_dir());
    })?;
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn test_endpoint() -> Endpoint {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Endpoint(format!(
            "{PIPE_PREFIX}java-analyzer-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn bind(endpoint: &Endpoint) -> Box<dyn Listener> {
        bind_daemon(endpoint).unwrap().expect("应能占下管道名").0
    }

    #[test]
    fn second_daemon_yields_to_the_running_one() {
        let endpoint = test_endpoint();
        assert!(connect_once(&endpoint).is_err());
        let listener = bind(&endpoint);
        assert!(bind_daemon(&endpoint).unwrap().is_none());
        // 探测的连接已经断开，不影响后面的客户端
        assert_eq!(listener.accept().unwrap().read(&mut [0; 8]).unwrap(), 0);
        let _client = connect_once(&endpoint).unwrap();
        listener.accept().unwrap();
        drop(listener);
        drop(_client);
        bind(&endpoint);
    }

    #[test]
    fn writes_go_through_while_a_read_is_pending() {
        let endpoint = test_endpoint();
        let listener = bind(&endpoint);
        let mut client = connect_once(&endpoint).unwrap();
        let mut server = listener.accept().unwrap();
        let mut reader = server.try_clone().unwrap();
        let pending = thread::spawn(move || {
            let mut buf = [0; 16];
            let n = reader.read(&mut buf).unwrap();
            buf[..n].to_vec()
        });
        thread::sleep(Duration::from_millis(100));
        server.write_all(b"from server").unwrap();
        let mut buf = [0; 11];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"from server");
        client.write_all(b"from client").unwrap();
        assert_eq!(pending.join().unwrap(), b"from client");
    }

    #[test]
    fn shutdown_ends_a_pending_read_and_delivers_written_data() {
        let endpoint = test_endpoint();
        let listener = bind(&endpoint);
        let mut client = connect_once(&endpoint).unwrap();
        let mut server = listener.accept().unwrap();
        let mut reader = server.try_clone().unwrap();
        let pending = thread::spawn(move || reader.read(&mut [0; 16]).unwrap());
        thread::sleep(Duration::from_millis(100));
        server.write_all(b"last response").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        assert_eq!(pending.join().unwrap(), 0);
        drop(server);
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"last response");
    }

    #[test]
    fn large_messages_cross_the_pipe_in_both_directions() {
        let endpoint = test_endpoint();
        let listener = bind(&endpoint);
        let mut client = connect_once(&endpoint).unwrap();
        let mut server = listener.accept().unwrap();
        let data: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
        let sent = data.clone();
        let echo = thread::spawn(move || {
            let mut buf = vec![0; sent.len()];
            server.read_exact(&mut buf).unwrap();
            server.write_all(&buf).unwrap();
        });
        client.write_all(&data).unwrap();
        let mut back = vec![0; data.len()];
        client.read_exact(&mut back).unwrap();
        echo.join().unwrap();
        assert!(back == data);
    }
}
